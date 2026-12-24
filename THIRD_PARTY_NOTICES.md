# Third-party notices

bucode is licensed GPL-3.0-or-later (see `LICENSE`). It builds on and bundles
the following components:

| Component | Use | License |
|---|---|---|
| [BUI](https://github.com/ppmpreetham/BUI) (`blenderui` 0.6 crate, `blenderui-sys` C kit, Blender UI code) | Native UI engine, window host, renderer, HTML/CSS engine, widgets | GPL-3.0-or-later. BUI itself contains code ported from Blender (GPL-3.0-or-later) and additional third-party components listed in BUI's `THIRD_PARTY_NOTICES.md`. |
| [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono) Regular and Bold | Bundled editor font (`assets/fonts/JetBrainsMono-*.ttf`) | SIL Open Font License 1.1 — see `assets/fonts/OFL.txt` |
| `png` crate 0.18 | PNG encoding for `--screenshot` | MIT OR Apache-2.0 |
| [rscode](https://github.com/rokartur/rscode) | Design inspiration for layering, command model and architecture; `bench/sampler.py` and the metric definitions in `bench/` are adapted from rscode's `port/tools/perf/bench` and `bench-memory.py` | Apache-2.0 |

Blender's UI engine and BUI are distributed under the GNU GPL; consequently
bucode is distributed under the GNU GPL-3.0-or-later as well.
