# Third-party notices

bucode is licensed GPL-3.0-or-later (see `LICENSE`). It builds on and bundles
the following components:

| Component | Use | License |
|---|---|---|
| [BUI](https://github.com/ppmpreetham/BUI) (`blenderui` 0.6 crate, `blenderui-sys` C kit, Blender UI code) | Native UI engine, window host, renderer, HTML/CSS engine, widgets | GPL-3.0-or-later. BUI itself contains code ported from Blender (GPL-3.0-or-later) and additional third-party components listed in BUI's `THIRD_PARTY_NOTICES.md`. |
| [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono) Regular and Bold | Bundled editor font (`assets/fonts/JetBrainsMono-*.ttf`) | SIL Open Font License 1.1 — see `assets/fonts/OFL.txt` |
| [Codicons](https://github.com/microsoft/vscode-codicons) | Bundled workbench icon font (`assets/fonts/codicon.ttf`) | MIT AND CC-BY-4.0 — see `assets/fonts/codicon-LICENSE-CODE.txt` and `assets/fonts/codicon-LICENSE.txt` |
| [Seti UI](https://github.com/jesseweed/seti-ui) via VS Code `theme-seti` | Bundled classic file icon font and mappings (`assets/fonts/seti.woff`, `assets/icons/seti-icon-theme.json`) | MIT — see `assets/fonts/seti-ThirdPartyNotices.txt` |
| `png` crate 0.18 | PNG encoding for `--screenshot` | MIT OR Apache-2.0 |
| `serde` / `serde_json` | JSON/JSONC settings, sessions, LSP protocol and extension-host messages | MIT OR Apache-2.0 |
| `syntect` 5 | TextMate grammar parsing for syntax highlighting | MIT |
| `two-face` 0.5 | Extra TextMate grammars and themes (TypeScript, TOML, Dockerfile, ...) | MIT OR Apache-2.0 |
| `fancy-regex` 0.16 | Pure-Rust regex engine used by syntect | MIT |
| `portable-pty` 0.9 | Pseudo-terminal sessions for the integrated terminal | MIT |
| `notify` 8 | Recursive filesystem watcher (inotify/FSEvents/ReadDirectoryChangesW) | CC0-1.0 OR MIT |
| [Bun](https://bun.sh) | Runtime for the extension host (optional; not bundled — required only when running extensions) | MIT |
| [rscode](https://github.com/rokartur/rscode) | Design inspiration for layering, command model and architecture; `bench/sampler.py`, the metric definitions in `bench/` and the `bench-first-call` test extension are adapted from rscode's `port/tools/perf/bench`, `bench-memory.py` and `port/fixtures/extensions/bench-first-call` | Apache-2.0 |

Blender's UI engine and BUI are distributed under the GNU GPL; consequently
bucode is distributed under the GNU GPL-3.0-or-later as well.
