# AGENTS.md — bucode engineering rules

bucode is a native Rust code editor built on BUI. Its purpose is to stay fast,
small, and memory-light while providing a VS Code-style workbench, LSP,
debugger, terminal, git, and VS Code extension host.

All agents and contributors must follow the rules below. When a rule conflicts
with a shortcut, the rule wins.

## 1. Non-negotiables

1. **Never write a wheel by hand when a proven crate exists.**
   - Use established, maintained crates for protocols, parsers, matchers,
     compression/archives, XML/JSONC, URI handling, terminal parsing, PTY,
     filesystem watching, syntax highlighting, etc.
   - Hand-written code is allowed only for bucode-specific glue, UI behavior,
     data models, and performance-critical hot paths where no suitable crate
     exists or where a crate would violate the benchmark budget. Even then,
     prove the need with research and measurements; document the reason in the
     commit message and a concise code comment.
2. **Benchmark must never regress.** It may only stay the same or improve.
   - Startup, full install footprint (single release binary), memory/PSS,
     thread/FD counts, typing latency, wheel scroll latency, large-file open,
     syntax/find performance, and idle CPU are product constraints.
   - Do not add a dependency or algorithm until its benchmark cost has been
     reasoned about and, where relevant, measured.
3. **Prove it is optimized before writing it.**
   - Before writing non-trivial logic, do multi-level tree thinking (see §3)
     and write down the optimization proof: hot/cold path, current complexity
     and allocations, proposed behavior, expected benchmark impact, and how you
     will verify it. If the proof is uncertain, prototype or microbenchmark in
     `/tmp` first.
   - After writing it, measure or test; if the benchmark regresses, revise or
     revert before committing.
4. **Research heavily first.**
   - Do not guess crate APIs, benchmarks, or protocol behavior. Inspect
     crates.io, docs.rs, downloaded crate sources, and upstream repositories.
   - For any new dependency or significant algorithm, compare at least 2–3
     credible options for maintenance, downloads/adoption, license, API fit,
     transitive dependencies, minimal feature set, binary-size cost, runtime
     performance, and memory behavior. Run a small measurement when uncertain.
5. **Commit small verified steps in Conventional Commits.**
   - Every coherent unit of work gets its own commit, e.g. `feat(scope): ...`,
     `fix(scope): ...`, `perf(scope): ...`, `refactor(scope): ...`,
     `test(scope): ...`, `docs(scope): ...`. See §6.
6. **Respect file ownership and keep changes scoped.**
   - Do not edit unrelated files. In multi-agent work, touch only the files
     assigned to you unless a minimal integration hook is explicitly agreed.
   - Never discard, reset, or commit another agent's uncommitted work.

## 2. Research and library selection

Before writing logic or adding a crate:

- Search crates.io and inspect docs.rs and the crate source. Check:
  - recent downloads and maintenance/update activity;
  - license compatibility (GPL-3.0-or-later project);
  - API coverage for the actual protocol/format (prefer official or
    rust-analyzer/server-ecosystem crates);
  - transitive dependency count/weight and `cargo tree`;
  - feature flags and default features;
  - binary-size and runtime impact with the release profile.
- Prefer minimal features, e.g. `default-features = false`, and only the
  feature actually needed. Avoid pulling TLS/async runtimes/encoders/legacy
  formats into the binary.
- Prefer crates already chosen for this repository unless research proves a
  better option:
  - LSP protocol types/framing: `lsp-types`, `lsp-server`
  - DAP protocol payloads: `dapts` (or a thoroughly researched equivalent)
  - JSONC: `jsonc-parser` with only `serde_json`
  - Globs: `globset` (disable default `log` feature unless needed)
  - VSIX archives/XML: `zip` (minimal deflate feature only) + `quick-xml`
  - HTML subset: `tl` (chosen over heavier full DOM stacks for footprint)
  - Terminal escape parsing: `vte`
  - Fuzzy matching: `nucleo-matcher`
  - Existing crates already used: `blenderui`, `portable-pty`, `notify`,
    `syntect`/`two-face`, `serde`/`serde_json`, `memchr`, `regex`,
    `fancy-regex`, `plist`, `png`
- Do not duplicate protocol structs/enums or hand-parse JSON/XML/HTML/ANSI/glob/
  archive/URI formats in application code. Convert typed crate data at module
  boundaries to small UI-facing types when needed.
- If a crate's API does not fit, inspect its source and consider alternatives
  before writing a fork or a shim. Do not fork a big crate into `src/`.
- No new dependency without checking:
  1. does an existing dependency already cover it?
  2. can a small existing crate cover it?
  3. what does it add to the release binary and startup path?
  4. does it add background threads, locks, global state, or unbounded caches?

## 3. Multi-level tree thinking and proof before code

Think top-down and bottom-up before editing:

1. **User action → UI event → workbench state → model/service → OS/syscall →
   render.** Identify every layer the change touches.
2. **Hot path vs cold path.** Typing, cursor movement, rendering, scrolling,
   incremental syntax, rope edits, view-map updates, and autocomplete are hot.
   Startup, config load, extension activation, workspace scan, git status, and
   debug/LSP startup are measured cold paths. File open of large files and
   search are hot for large workspaces.
3. **Cost budget.** State expected time/memory/allocations/I/O/locks per call.
   Avoid `String`/`Vec` allocations, cloning documents, regex compilation,
   disk I/O, thread spawn, and layout invalidation in per-keystroke or
   per-frame paths. Cache/compile once, reuse buffers, use `Arc`/`Rc`/`Cow`
   appropriately, keep caches bounded and cleared on state changes.
4. **Lifecycle and failure.** Consider startup failure, crash/EOF, cancellation,
   shutdown/drop, stale responses/generations, version guards, cleanup of
   children/threads/watchers/temp files, and path/scheme validation.
5. **Benchmark proof.** Before implementation, write the expected impact:
   - affected benchmark or microbenchmark;
   - current complexity/allocation/startup/memory cost;
   - why the new crate/algorithm should be equal or better;
   - verification command (module test, bench script, or size check).
   If no benchmark exists for the path, add a focused microbenchmark or reason
   from measured numbers. Do not ship “probably faster” changes.

Relevant local tools and baselines:

- Release binary footprint: `cargo build --locked --release` then compare
  `target/release/bucode` size; harness in `bench/footprint.py`.
- Whole-app benchmark and methodology: `bench/README.md`, `bench/run.sh`,
  `bench/typing.py`, `bench/scroll.py`, `bench/openfile.py`, `bench/large_file.py`.
- Internal probes/benches: `src/bin/largefile-bench.rs`,
  `src/bin/scroll-bench.rs`, `src/bin/typing-probe.rs`.
- Record the baseline and post-change measurement in the commit message or
  final report. “Benchmark should only go up” means better numbers: lower
  latency, lower memory/footprint, same or faster throughput.

## 4. Repository architecture rules

Read `ARCHITECTURE.md` before changing a subsystem. Key invariants:

- `src/model/` is UI-free: no `blenderui` imports, no window state.
- `Workbench` (`src/workbench/`) owns all UI/editor state; views read it during
  render. Background services communicate through `UiSender`/`WeakEntity`.
- Commands are the single action path where one exists.
- Avoid blocking the UI thread. Never do unbounded work, sleeps, or process/IO
  waits on the UI thread.
- Preserve existing public behavior and tests. Add focused unit tests in the
  source module for model/service logic and integration tests only when needed.
- Keep resource ownership explicit: kill/reap child processes, join/stop
  threads, remove temp files, and dispose subscriptions/timers.
- Treat external input (LSP/DAP messages, extension JSON/manifests, VSIX
  paths, terminal output) as untrusted: validate bounds, paths, schemes,
  recursion depth, and sizes.

## 5. Verification and workflow

- Default to offline Cargo commands in this environment:
  - `cargo check --all-targets --offline`
  - `cargo test --offline --no-fail-fast` (or targeted `--lib --test ...`)
  - `node --check src/services/exthost/host.js` and
    `node --check src/services/exthost/vscode-shim.js` (or `bun build`) after
    JS edits.
- Do not run `cargo fmt` repo-wide. Format only files you changed (or ensure
  your edits follow surrounding style) and check `git diff --check`.
- Do not leave warnings/dead code introduced by your change.
- For protocol/schema changes, verify against realistic mock fixtures and the
  actual integration tests (`tests/support/mock_lsp.py`, `mock_dap.py`, etc.).
- Before reporting completion, report:
  - what changed and which crates/algorithms were used;
  - benchmark/optimization evidence and commands run;
  - tests/checks run and any failures outside your ownership.

## 6. Commit protocol

Commit early and often: one small, coherent, verified change per commit. Do
not leave large unrelated diffs sitting in the working tree.

### Format

Use Conventional Commits:

```text
<type>(<scope>): <short imperative summary>

<why the change is needed and what it affects>

- key implementation detail / crate used
- benchmark evidence (baseline -> after) if applicable
- tests run
```

Types: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `build`, `chore`,
`style`. Examples:

- `feat(lsp): wire hover tooltip and auto-completion triggers`
- `refactor(lsp): adopt lsp-types and lsp-server framing`
- `refactor(dap): use dapts protocol payloads`
- `perf(fuzzy): replace custom matcher with nucleo-matcher`
- `fix(exthost): guard configuration updates against prototype pollution`
- `test(model): cover JSONC parsing with jsonc-parser`

### Rules

- Stage only files you own: `git add path1 path2 ...` (or `git add -p`).
  Never use `git add -A` / `git commit -a` during multi-agent work.
- Commit only after the scoped change compiles and targeted tests pass (or
  isolated equivalent verification if unrelated in-progress work blocks the
  shared tree); note that in the commit body/report.
- Do not amend, rebase, reset, force-push, or push unless explicitly asked.
- Do not commit scratch files, temp dirs, benchmark output noise, or secrets.
- If a bench/check reveals a regression, fix or revert before committing.
- Keep commits reviewable: one concern per commit; if a task grows, split it
  into small conventional commits as each piece lands.

## 7. Subagent delegation and parallelism

Use subagents heavily. For any non-trivial task, decompose the work and
delegate independent pieces instead of doing everything serially in one agent.

- **Break work down aggressively.** Leave one lead agent per task and split
  the remaining work into parallel, self-contained subagents by subsystem,
  file ownership, crate migration, implementation, tests, research, or
  benchmark verification. Each subagent should also spawn further subagents
  for separable parts of its own assignment rather than working serially when
  parallel work is available.
- **Give every subagent a complete brief:** goal, owned files (disjoint from
  all other active agents), constraints from this file, relevant crate/API
  research, optimization proof expectations, verification commands, and commit
  instructions.
- **No shared-file collisions.** Only one agent may edit a file at a time.
  Integration hooks in shared files (`mod.rs`, `editor.rs`, `Cargo.toml`,
  etc.) need an explicit owner or must be isolated. Children must not overwrite
  another agent's changes and must not touch unrelated files.
- **Small isolated commits.** Subagents must commit coherent verified chunks
  in Conventional Commit style using explicit `git add <owned files>` (never
  `git add -A` or `git commit -a` while other agents have uncommitted work).
  If unrelated in-progress work blocks a full build/test, run isolated or
  targeted verification and note that in the commit body/report.
- **Lead owns integration.** The lead agent collects child results, resolves
  interface mismatches, runs the final `cargo check --all-targets --offline`,
  full tests, and relevant benchmarks, then makes integration commits. Review
  child diffs for correctness, benchmark impact, and adherence to §1–§5 before
  accepting them.
- **Avoid duplicated or trivial delegation.** Do not spawn agents on the same
  files or repeat already-running work; use parallel children when their
  scopes are genuinely independent. Keep each child's report concrete:
  changed files, crates used, commands/results, and deferred items.
