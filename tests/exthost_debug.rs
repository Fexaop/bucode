// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// End-to-end test bridging the Bun extension host's `vscode.debug` shim to
// bucode's core DAP debugger: breakpoint sync, start/stop requests and session
// lifecycle events, driven through extension commands in a headless workbench.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use blenderui::prelude::*;
use bucode::workbench::{LINE_H, TEXT_PAD, Workbench};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

thread_local! {
    static TEMP_DIR_GUARDS: RefCell<Vec<TempDirGuard>> = RefCell::new(Vec::new());
}

fn register_temp_dir(path: &Path) {
    TEMP_DIR_GUARDS.with(|guards| guards.borrow_mut().push(TempDirGuard(path.to_path_buf())));
}

fn temp_config(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "bucode-extdbg-cfg-{}-{}-{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    register_temp_dir(&dir);
    dir
}

fn temp_dir(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "bucode-extdbg-{}-{}-{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    register_temp_dir(&dir);
    dir
}

/// Kills and reaps a child process on drop so a panic never leaks a live
/// mock server.
struct ChildGuard {
    child: std::process::Child,
}

impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self { child }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn open_with_config(
    cx: &mut App,
    initial: Option<&Path>,
    config: &Path,
) -> WindowHandle<Workbench> {
    // These tests keep their fixture extensions in <workspace>/.bucode/extensions,
    // which requires the user-level workspace-extension trust opt-in.
    let settings_path = config.join("User/settings.json");
    std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    let mut settings = std::fs::read_to_string(&settings_path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = settings.as_object_mut() {
        obj.insert(
            "bucode.extensions.trustWorkspaceLocal".into(),
            serde_json::Value::Bool(true),
        );
    }
    std::fs::write(&settings_path, serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(1280.0), px(800.0)),
        })),
        window_decorations: WindowDecorations::Client,
        ..Default::default()
    };
    let initial = initial.map(|p| p.to_path_buf());
    let config = config.to_path_buf();
    let h = cx
        .open_window(opts, |_, cx| {
            cx.new(|_| Workbench::new_with_config(initial.as_deref(), Some(config)))
        })
        .unwrap();
    for _ in 0..4 {
        cx.draw(h.id);
    }
    h
}

fn wb<'a>(h: &WindowHandle<Workbench>, cx: &'a App) -> &'a Workbench {
    h.root().read(cx)
}

fn type_str(cx: &mut App, w: WindowId, s: &str) {
    for ch in s.chars() {
        let mut buf = [0u8; 4];
        let t = ch.encode_utf8(&mut buf);
        let key = match ch {
            ' ' => "space".to_string(),
            '\n' => "Return".to_string(),
            c => c.to_string(),
        };
        cx.simulate_key(w, t, &key);
    }
}

fn pump_until(
    cx: &mut App,
    w: WindowId,
    h: &WindowHandle<Workbench>,
    timeout: std::time::Duration,
    cond: impl Fn(&Workbench) -> bool,
) -> bool {
    let start = std::time::Instant::now();
    loop {
        cx.run_pending();
        cx.draw(w);
        if cond(wb(h, cx)) {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
}

fn run_palette_command(cx: &mut App, w: WindowId, query: &str) {
    cx.simulate_key_with(w, "", "p", true, true);
    cx.draw(w);
    type_str(cx, w, query);
    cx.draw(w);
    cx.simulate_key(w, "", "Return");
    cx.draw(w);
}

fn point_for(h: &WindowHandle<Workbench>, cx: &App, line: usize, col: usize) -> (f32, f32) {
    let w = wb(h, cx);
    let open = w.active_doc().unwrap();
    let disp = bucode::model::document::display_col(&open.doc.line(line), col) as f32;
    let x = w.geom.vp_x + w.gutter_w + TEXT_PAD + disp * w.char_w + 1.0;
    let y = w.geom.vp_y + line as f32 * LINE_H - open.scroll_y + LINE_H / 2.0;
    (x, y)
}

fn status_text(h: &WindowHandle<Workbench>, cx: &App) -> String {
    wb(h, cx)
        .ext_status_items
        .values()
        .map(|item| item.text.clone())
        .find(|text| text.starts_with("dbg:"))
        .unwrap_or_default()
}

fn fnbp_status(h: &WindowHandle<Workbench>, cx: &App) -> String {
    fnbp_status_items(wb(h, cx))
}

fn fnbp_status_items(workbench: &Workbench) -> String {
    workbench
        .ext_status_items
        .values()
        .map(|item| item.text.clone())
        .find(|text| text.starts_with("fnbp:"))
        .unwrap_or_default()
}

fn api_status_items(workbench: &Workbench) -> String {
    workbench
        .ext_status_items
        .values()
        .map(|item| item.text.clone())
        .find(|text| text.starts_with("api:"))
        .unwrap_or_default()
}

fn f5prov_status_items(workbench: &Workbench) -> String {
    workbench
        .ext_status_items
        .values()
        .map(|item| item.text.clone())
        .find(|text| text.starts_with("f5prov:"))
        .unwrap_or_default()
}

fn desc_status_items(workbench: &Workbench) -> String {
    workbench
        .ext_status_items
        .values()
        .map(|item| item.text.clone())
        .find(|text| text.starts_with("desc:"))
        .unwrap_or_default()
}

fn inline_status_items(workbench: &Workbench) -> String {
    workbench
        .ext_status_items
        .values()
        .map(|item| item.text.clone())
        .find(|text| text.starts_with("inlinebp:"))
        .unwrap_or_default()
}

fn srv_status_items(workbench: &Workbench) -> String {
    workbench
        .ext_status_items
        .values()
        .map(|item| item.text.clone())
        .find(|text| text.starts_with("srv:"))
        .unwrap_or_default()
}

#[test]
fn extension_debug_api_drives_core_dap_session() {
    let dir = temp_dir("debug");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let file_canon = file.canonicalize().unwrap();

    let cfg = temp_config("debug");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_dap.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(r#"{{ "bucode.debugAdapters": {{ "mock": ["python3", {script_json}] }} }}"#),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    std::fs::write(
        dir.join(".vscode/launch.json"),
        r#"{
            "version": "0.2.0",
            "configurations": [
                {
                    "name": "Mock Debug",
                    "type": "mock",
                    "request": "launch",
                    "program": "${workspaceFolder}/main.rs",
                    "cwd": "${workspaceFolder}",
                    "repeat": 1
                }
            ]
        }"#,
    )
    .unwrap();

    let ext_dir = dir.join(".bucode/extensions/debugdemo");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "debugdemo",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [
                    { "command": "debugdemo.start", "title": "Debug Demo Start" },
                    { "command": "debugdemo.stop", "title": "Debug Demo Stop" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
const path = require('path');

let status;
let started = [];
let terminated = [];
let changes = [];

exports.activate = function () {
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 5);
  status.text = 'dbg:idle';
  status.show();

  vscode.debug.onDidStartDebugSession(function (session) {
    started.push(session.name + ':' + session.type + ':' + session.id);
    status.text = 'dbg:start:' + session.name + ':' + session.type + ':' + session.id + ':' +
      (session.workspaceFolder ? session.workspaceFolder.uri.fsPath : 'none');
  });
  vscode.debug.onDidTerminateDebugSession(function (session) {
    terminated.push(session.name);
    status.text = 'dbg:terminate:' + session.name + ':' + terminated.length;
  });
  vscode.debug.onDidChangeBreakpoints(function (event) {
    changes.push(event.added.length + '/' + event.removed.length + '/' + event.changed.length);
    if (event.added.length) {
      status.text = 'dbg:bp-added:' + event.added[0].location.range.start.line + ':' + event.added[0].id;
    } else if (event.removed.length) {
      status.text = 'dbg:bp-removed:' + event.removed[0].location.range.start.line + ':' + event.removed.length;
    }
  });

  vscode.commands.registerCommand('debugdemo.start', async function () {
    const root = vscode.workspace.rootPath;
    const uri = vscode.Uri.file(path.join(root, 'main.rs'));
    const bp = new vscode.SourceBreakpoint(
      new vscode.Location(uri, new vscode.Position(3, 0)),
      true,
      'x == 42',
      '2',
      undefined
    );
    vscode.debug.addBreakpoints([bp]);
    const ok = await vscode.debug.startDebugging(undefined, 'Mock Debug');
    const active = vscode.debug.activeDebugSession;
    status.text =
      'dbg:started-result:' + ok + ':' +
      (active ? active.name + '/' + active.type + '/' + active.configuration.type : 'none') + ':' +
      'events=' + started.length + ':' +
      'bps=' + vscode.debug.breakpoints.length + ':' +
      'changes=' + changes.join(',');
    return { ok: ok, active: active ? active.name : null };
  });

  vscode.commands.registerCommand('debugdemo.stop', async function () {
    await vscode.debug.stopDebugging(vscode.debug.activeDebugSession);
    status.text =
      'dbg:stopped:' + terminated.length + ':' +
      (vscode.debug.activeDebugSession ? 'active' : 'inactive') + ':' +
      'changes=' + changes.join(',');
    return 'stopped';
  });

  return {};
};
"#,
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.ext_commands.iter().any(|c| c.command == "debugdemo.start")
                && wb.ext_commands.iter().any(|c| c.command == "debugdemo.stop")
        });
        assert!(
            ready,
            "extension host did not become ready; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }

        // Run the extension command that adds a breakpoint and starts the
        // mock launch configuration.
        run_palette_command(cx, w, "Debug Demo Start");
        let started = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.is_active()
                && wb
                    .debug
                    .breakpoints
                    .state_for(&file_canon, 3)
                    .is_some()
                && wb
                    .ext_status_items
                    .values()
                    .any(|item| item.text.starts_with("dbg:started-result:true:"))
        });
        assert!(
            started,
            "startDebugging did not start the core session; status={:?} ext_status={:?} output={:?}",
            wb(&h, cx).status_message,
            status_text(&h, cx),
            wb(&h, cx).lsp_output
        );
        {
            let wb = wb(&h, cx);
            assert!(
                wb.debug.breakpoints.state_for(&file_canon, 3).is_some(),
                "extension breakpoint missing from core store: {:?}",
                wb.debug.breakpoints.all()
            );
            let text = status_text(&h, cx);
            assert!(
                text.contains("Mock Debug/mock/mock"),
                "activeDebugSession info missing: {text}"
            );
            assert!(text.contains("events=1"), "onDidStart event missing: {text}");
            assert!(text.contains("bps=1"), "shim breakpoints missing: {text}");
            assert!(
                text.contains("changes=1/0/0") || text.contains("changes=1/0/0,0/0/"),
                "onDidChangeBreakpoints added event missing: {text}"
            );
        }

        // The breakpoint reached the mock DAP adapter: the mock sets its
        // current line from `setBreakpoints` and pauses with reason
        // "breakpoint" on that line.
        let paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.is_paused()
                && wb.debug.stop_reason.as_deref() == Some("breakpoint")
                && wb.debug
                    .breakpoints
                    .all()
                    .iter()
                    .any(|bp| bp.path == file_canon && bp.line == 3 && bp.verified)
        });
        assert!(
            paused,
            "breakpoint did not reach mock adapter or did not verify; status={:?} breakpoints={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).debug.breakpoints.all(),
            wb(&h, cx).debug.output
        );
        assert!(
            wb(&h, cx)
                .debug
                .output
                .iter()
                .any(|line| line.contains("Set breakpoints: lines=[4]")),
            "mock adapter did not report breakpoint line 4: {:?}",
            wb(&h, cx).debug.output
        );

        // Stop through the extension API: core session ends and the extension
        // receives onDidTerminateDebugSession.
        run_palette_command(cx, w, "Debug Demo Stop");
        let stopped = pump_until(cx, w, &h, timeout, |wb| {
            !wb.debug.is_active()
                && wb
                    .ext_status_items
                    .values()
                    .any(|item| item.text.starts_with("dbg:stopped:1:inactive"))
        });
        assert!(
            stopped,
            "stopDebugging did not end the session; status={:?} ext_status={:?} output={:?}",
            wb(&h, cx).status_message,
            status_text(&h, cx),
            wb(&h, cx).lsp_output
        );
        let final_text = status_text(&h, cx);
        assert!(
            final_text.contains("dbg:stopped:1:inactive"),
            "termination event missing: {final_text}"
        );

        // A breakpoint toggled in the UI reaches the extension's
        // onDidChangeBreakpoints handler too.
        let (x, y) = point_for(&h, cx, 4, 0);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        cx.simulate_key(w, "", "F9");
        cx.draw(w);
        let added_in_ui = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.has_breakpoint(&file_canon, 4)
                && wb
                    .ext_status_items
                    .values()
                    .any(|item| item.text.starts_with("dbg:bp-added:4:"))
        });
        assert!(
            added_in_ui,
            "UI breakpoint did not reach extension; status={:?} output={:?}",
            status_text(&h, cx),
            wb(&h, cx).lsp_output
        );
        cx.simulate_key(w, "", "F9");
        cx.draw(w);
        let removed_in_ui = pump_until(cx, w, &h, timeout, |wb| {
            !wb.debug.has_breakpoint(&file_canon, 4)
                && wb
                    .ext_status_items
                    .values()
                    .any(|item| item.text.starts_with("dbg:bp-removed:4:1"))
        });
        assert!(
            removed_in_ui,
            "UI breakpoint removal did not reach extension; status={:?} output={:?}",
            status_text(&h, cx),
            wb(&h, cx).lsp_output
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_function_breakpoints_sync_with_core_and_dap() {
    use bucode::workbench::{DebugStatus, Overlay};

    let dir = temp_dir("fnbp");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();

    let cfg = temp_config("fnbp");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_dap.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(r#"{{ "bucode.debugAdapters": {{ "mock": ["python3", {script_json}] }} }}"#),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    let log_path = dir.join("fnbp-dap.log");
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [
            {
                "name": "Mock Debug",
                "type": "mock",
                "request": "launch",
                "program": "${workspaceFolder}/main.rs",
                "cwd": "${workspaceFolder}",
                "env": { "MOCK_DAP_LOG": log_path.display().to_string() }
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();

    let ext_dir = dir.join(".bucode/extensions/fnpbdemo");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "fnpbdemo",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [
                    { "command": "fnbp.start", "title": "Fn Start" },
                    { "command": "fnbp.stop", "title": "Fn Stop" },
                    { "command": "fnbp.add", "title": "Fn Add" },
                    { "command": "fnbp.update", "title": "Fn Update" },
                    { "command": "fnbp.remove", "title": "Fn Remove" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');

let status;
let events = [];
let notes = [];
let addedBp;

function describe(bp) {
  if (!bp) return 'none';
  return [
    bp instanceof vscode.FunctionBreakpoint ? 'fn' : 'src',
    bp.functionName || '',
    bp.enabled ? '1' : '0',
    bp.condition === undefined ? '-' : bp.condition,
    bp.hitCondition === undefined ? '-' : bp.hitCondition,
    bp.verified ? 'v1' : 'v0',
  ].join('|');
}

function snapshot() {
  return vscode.debug.breakpoints.map(describe).join(';');
}

function publish(label) {
  if (!status) return;
  status.text =
    'fnbp:' + label + ':' + notes.join('+') +
    ':snap=' + snapshot() +
    ':events=' + events.join(',');
}

exports.activate = function () {
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 5);
  status.text = 'fnbp:init';
  status.show();
  vscode.debug.onDidStartDebugSession(function (session) {
    notes.push('start:' + session.name);
    publish('session');
  });
  vscode.debug.onDidTerminateDebugSession(function (session) {
    notes.push('stop:' + session.name);
    publish('session');
  });
  vscode.debug.onDidChangeBreakpoints(function (event) {
    events.push(event.added.length + '/' + event.removed.length + '/' + event.changed.length);
    publish('change');
  });

  vscode.commands.registerCommand('fnbp.start', async function () {
    const ok = await vscode.debug.startDebugging(undefined, 'Mock Debug');
    notes.push('started:' + ok);
    publish('start');
    return ok;
  });
  vscode.commands.registerCommand('fnbp.stop', async function () {
    await vscode.debug.stopDebugging(vscode.debug.activeDebugSession);
    publish('stop');
    return 'stopped';
  });
  vscode.commands.registerCommand('fnbp.add', function () {
    addedBp = new vscode.FunctionBreakpoint('compute', true, 'x > 0', '2');
    const ctor =
      addedBp.functionName === 'compute' &&
      addedBp.condition === 'x > 0' &&
      addedBp.hitCondition === '2' &&
      addedBp.enabled === true &&
      addedBp.id === 'function:compute' &&
      addedBp instanceof vscode.FunctionBreakpoint &&
      addedBp instanceof vscode.Breakpoint;
    notes.push('ctor=' + ctor);
    vscode.debug.addBreakpoints([addedBp]);
    publish('add');
    return ctor;
  });
  vscode.commands.registerCommand('fnbp.update', function () {
    vscode.debug.addBreakpoints([
      new vscode.FunctionBreakpoint('compute', true, 'x > 5', '3'),
    ]);
    notes.push('update-called');
    publish('update');
    return 'updated';
  });
  vscode.commands.registerCommand('fnbp.remove', function () {
    const targets = vscode.debug.breakpoints.filter(function (bp) {
      return bp instanceof vscode.FunctionBreakpoint && bp.functionName === 'compute';
    });
    notes.push('remove-targets=' + targets.length);
    vscode.debug.removeBreakpoints(targets);
    publish('remove');
    return 'removed';
  });
  return {};
};
"#,
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(20);
    let read_records = || -> Vec<serde_json::Value> {
        std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect()
    };
    let last_request = |name: &str| -> Option<serde_json::Value> {
        read_records()
            .into_iter()
            .rev()
            .find(|record| record["event"] == name)
    };

    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.ext_commands.iter().any(|c| c.command == "fnbp.start")
                && wb.ext_commands.iter().any(|c| c.command == "fnbp.add")
                && fnbp_status_items(wb).starts_with("fnbp:init")
        });
        assert!(
            ready,
            "extension host did not become ready; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );

        run_palette_command(cx, w, "Fn Start");
        let started = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.is_active()
                && wb.debug.status == DebugStatus::Paused
                && wb.debug.supports_function_breakpoints
                && fnbp_status_items(wb).contains("started:true")
        });
        assert!(
            started,
            "debug session did not start; status={:?} ext={:?} output={:?}",
            wb(&h, cx).status_message,
            fnbp_status(&h, cx),
            wb(&h, cx).debug.output
        );

        // Extension -> core -> DAP: constructor fields and condition/hitCondition
        // reach the adapter and verification flows back into the shim.
        run_palette_command(cx, w, "Fn Add");
        let added = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.function_breakpoints.len() == 1
                && wb.debug.function_breakpoints[0].name == "compute"
                && wb.debug.function_breakpoints[0].condition.as_deref() == Some("x > 0")
                && wb.debug.function_breakpoints[0].hit_condition.as_deref() == Some("2")
                && wb.debug.function_breakpoints[0].enabled
                && wb.debug.function_breakpoints[0].verified
                && fnbp_status_items(wb).contains("ctor=true")
                && fnbp_status_items(wb).contains("fn|compute|1|x > 0|2|v1")
        });
        assert!(
            added,
            "extension function breakpoint did not sync/verify: core={:?} ext={:?} output={:?}",
            wb(&h, cx).debug.function_breakpoints,
            fnbp_status(&h, cx),
            wb(&h, cx).debug.output
        );
        let request = last_request("setFunctionBreakpoints").expect("function request");
        assert_eq!(
            request["data"]["breakpoints"],
            serde_json::json!([{ "name": "compute", "condition": "x > 0", "hitCondition": "2" }])
        );
        {
            let text = fnbp_status(&h, cx);
            assert!(text.contains("1/0/0"), "added event missing: {text}");
            assert!(text.contains("0/0/1"), "verified change event missing: {text}");
        }

        // Extension updates condition/hitCondition for the same function.
        run_palette_command(cx, w, "Fn Update");
        let updated = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.function_breakpoints.len() == 1
                && wb.debug.function_breakpoints[0].condition.as_deref() == Some("x > 5")
                && wb.debug.function_breakpoints[0].hit_condition.as_deref() == Some("3")
                && wb.debug.function_breakpoints[0].verified
                && fnbp_status_items(wb).contains("fn|compute|1|x > 5|3|v1")
        });
        assert!(
            updated,
            "extension function breakpoint update did not sync: core={:?} ext={:?} output={:?}",
            wb(&h, cx).debug.function_breakpoints,
            fnbp_status(&h, cx),
            wb(&h, cx).debug.output
        );
        let request = last_request("setFunctionBreakpoints").expect("updated request");
        assert_eq!(
            request["data"]["breakpoints"],
            serde_json::json!([{ "name": "compute", "condition": "x > 5", "hitCondition": "3" }])
        );
        let text = fnbp_status(&h, cx);
        assert!(text.contains("update-called"), "update note missing: {text}");

        // Extension removes it: core list clears and DAP receives an empty list.
        run_palette_command(cx, w, "Fn Remove");
        let removed = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.function_breakpoints.is_empty()
                && fnbp_status_items(wb).contains("remove-targets=1")
                && fnbp_status_items(wb).contains("0/1/0")
                && !fnbp_status_items(wb).contains("fn|compute")
        });
        assert!(
            removed,
            "extension function breakpoint removal did not sync: core={:?} ext={:?} output={:?}",
            wb(&h, cx).debug.function_breakpoints,
            fnbp_status(&h, cx),
            wb(&h, cx).debug.output
        );
        let request = last_request("setFunctionBreakpoints").expect("empty request");
        assert_eq!(request["data"]["breakpoints"], serde_json::json!([]));

        // Core UI -> extension: adding a function breakpoint in the sidebar
        // mirrors a FunctionBreakpoint into `vscode.debug.breakpoints`.
        cx.draw(w);
        let add_fn = cx
            .element_bounds(w, "debug-add-function-breakpoint")
            .expect("add function breakpoint control");
        cx.simulate_click(w, add_fn.origin.x + 12.0, add_fn.origin.y + 8.0);
        cx.draw(w);
        match &wb(&h, cx).overlay {
            Overlay::Input(state) => assert_eq!(state.title, "Add Function Breakpoint"),
            other => panic!("expected function breakpoint input, got {other:?}"),
        }
        type_str(cx, w, "ui_fn");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let ui_added = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.function_breakpoints.len() == 1
                && wb.debug.function_breakpoints[0].name == "ui_fn"
                && wb.debug.function_breakpoints[0].verified
                && fnbp_status_items(wb).contains("fn|ui_fn|1|-|-|v1")
        });
        assert!(
            ui_added,
            "core function breakpoint did not mirror to extension: core={:?} ext={:?} output={:?}",
            wb(&h, cx).debug.function_breakpoints,
            fnbp_status(&h, cx),
            wb(&h, cx).debug.output
        );
        let request = last_request("setFunctionBreakpoints").expect("ui function request");
        assert_eq!(
            request["data"]["breakpoints"],
            serde_json::json!([{ "name": "ui_fn" }])
        );
        let text = fnbp_status(&h, cx);
        assert!(text.contains("1/0/0"), "core->ext added event missing: {text}");

        // Core UI removal also fires a removed event in the extension.
        let remove_fn = cx
            .element_bounds(w, "bp-fn-remove-0")
            .expect("remove function breakpoint control");
        cx.simulate_click(w, remove_fn.origin.x + 4.0, remove_fn.origin.y + 8.0);
        cx.draw(w);
        let ui_removed = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.function_breakpoints.is_empty()
                && !fnbp_status_items(wb).contains("fn|ui_fn")
                && fnbp_status_items(wb).contains("0/1/0")
        });
        assert!(
            ui_removed,
            "core function breakpoint removal did not mirror to extension: ext={:?} output={:?}",
            fnbp_status(&h, cx),
            wb(&h, cx).debug.output
        );
        let request = last_request("setFunctionBreakpoints").expect("ui empty request");
        assert_eq!(request["data"]["breakpoints"], serde_json::json!([]));

        run_palette_command(cx, w, "Fn Stop");
        let stopped = pump_until(cx, w, &h, timeout, |wb| {
            !wb.debug.is_active() && fnbp_status_items(wb).contains("stop:Mock Debug")
        });
        assert!(
            stopped,
            "debug session did not stop; ext={:?} output={:?}",
            fnbp_status(&h, cx),
            wb(&h, cx).debug.output
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_debug_configuration_provider_tracker_console_and_custom_events() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-apis");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();

    let cfg = temp_config("debug-apis");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_dap.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(r#"{{ "bucode.debugAdapters": {{ "mock": ["python3", {script_json}] }} }}"#),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join(".bucode")).unwrap();
    let log_path = dir.join("debug-apis-dap.log");
    let log_string = log_path.display().to_string();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [
            {
                "name": "Provider Config",
                "type": "mock",
                "request": "launch",
                "program": "${workspaceFolder}/main.rs",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true,
                "customEvents": [
                    { "event": "myCustomEvent", "body": { "answer": 42 } }
                ]
            },
            {
                "name": "Cancel Config",
                "type": "mock",
                "request": "launch",
                "program": "${workspaceFolder}/main.rs",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true
            }
        ]
    });
    // Store configs in .bucode/launch.json so .vscode/launch.json stays absent
    // for the provideDebugConfigurations/create-launch check later.
    std::fs::write(
        dir.join(".bucode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();

    let ext_dir = dir.join(".bucode/extensions/debugapis");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "debugapis",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [
                    { "command": "api.start", "title": "Api Start" },
                    { "command": "api.cancel", "title": "Api Cancel" },
                    { "command": "api.stop", "title": "Api Stop" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');

let status;
let startResult = null;
let cancelResult = null;
let consoleDone = '';
const providerCalls = [];
const toSeen = [];
const fromSeen = [];
const customEvents = [];
const activeChanges = [];
let trackerFlags = '';

function uniq(values) {
  const out = [];
  for (const value of values) if (!out.includes(value)) out.push(value);
  return out.join('/');
}

function publish(label) {
  if (!status) return;
  status.text =
    'api:' + label +
    '|providers=' + providerCalls.join(',') +
    '|kind=' + (vscode.DebugConfigurationProviderTriggerKind &&
      vscode.DebugConfigurationProviderTriggerKind.Initial === 1 ? 'ok' : 'bad') +
    '|to=' + uniq(toSeen) +
    '|from=' + uniq(fromSeen) +
    '|flags=' + trackerFlags +
    '|active=' + activeChanges.join(',') +
    '|custom=' + customEvents.join(';') +
    '|start=' + startResult +
    '|cancel=' + cancelResult +
    '|console=' + consoleDone;
}

exports.activate = function (context) {
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 5);
  status.text = 'api:init';
  status.show();

  const provider = {
    provideDebugConfigurations(folder, token) {
      providerCalls.push('provide');
      publish('provide');
      return [{
        name: 'Generated Config',
        type: 'mock',
        request: 'launch',
        program: (folder ? folder.uri.fsPath : '${workspaceFolder}') + '/main.rs',
        stopOnEntry: true
      }];
    },
    resolveDebugConfiguration(folder, config, token) {
      providerCalls.push('raw:' + String(config.name || ''));
      publish('provider');
      if (config.name === 'Cancel Config') return undefined;
      config.args = ['--provider'];
      config.stopOnEntry = true;
      return config;
    },
    resolveDebugConfigurationWithSubstitutedVariables(folder, config, token) {
      const args = Array.isArray(config.args) ? config.args : [];
      providerCalls.push('sub:' + args.join('+'));
      const substituted = typeof config.program === 'string' &&
        config.program.indexOf('${workspaceFolder}') < 0;
      config.args = args.concat(['--substituted=' + substituted]);
      publish('provider');
      return config;
    }
  };
  context.subscriptions.push(
    vscode.debug.registerDebugConfigurationProvider(
      'mock',
      provider,
      vscode.DebugConfigurationProviderTriggerKind.Initial
    )
  );
  const dynamicProvider = {
    provideDebugConfigurations() {
      providerCalls.push('provide-dynamic');
      return [{ name: 'Dynamic Config', type: 'mock', request: 'launch' }];
    }
  };
  context.subscriptions.push(
    vscode.debug.registerDebugConfigurationProvider(
      'mock',
      dynamicProvider,
      vscode.DebugConfigurationProviderTriggerKind.Dynamic
    )
  );

  context.subscriptions.push(
    vscode.debug.registerDebugAdapterTrackerFactory('mock', {
      createDebugAdapterTracker(session) {
        trackerFlags += 'created:' + session.type + ';';
        publish('tracker');
        return {
          onWillStartSession() {
            trackerFlags += 'start;';
            publish('tracker');
          },
          onWillReceiveMessage(message) {
            if (message && typeof message === 'object') {
              toSeen.push(message.type === 'request' ? String(message.command || 'request') : String(message.type || 'msg'));
              publish('tracker');
            }
          },
          onDidSendMessage(message) {
            if (message && typeof message === 'object') {
              const key = message.type === 'response'
                ? 'res:' + String(message.command || '')
                : message.type === 'event'
                  ? 'ev:' + String(message.event || '')
                  : String(message.type || 'msg');
              fromSeen.push(key);
              publish('tracker');
            }
          },
          onWillStopSession() {
            trackerFlags += 'stop;';
            publish('tracker');
          },
          onExit(code) {
            trackerFlags += 'exit:' + String(code) + ';';
            publish('tracker');
          },
          dispose() {
            trackerFlags += 'disposed;';
            publish('tracker');
          }
        };
      }
    })
  );

  context.subscriptions.push(
    vscode.debug.onDidChangeActiveDebugSession(function (session) {
      activeChanges.push(session ? session.name : 'none');
      publish('active');
    })
  );
  context.subscriptions.push(
    vscode.debug.onDidReceiveDebugSessionCustomEvent(function (event) {
      customEvents.push(String(event.event) + ':' + JSON.stringify(event.body));
      publish('custom');
    })
  );

  vscode.commands.registerCommand('api.start', async function () {
    const ok = await vscode.debug.startDebugging(undefined, 'Provider Config');
    startResult = ok;
    if (ok && vscode.debug.activeDebugConsole) {
      vscode.debug.activeDebugConsole.append('EXT_PART1');
      vscode.debug.activeDebugConsole.appendLine('PART2');
      vscode.debug.activeDebugConsole.appendLine('EXT_LINE');
      consoleDone = 'sent';
    }
    publish('started');
    return ok;
  });
  vscode.commands.registerCommand('api.cancel', async function () {
    const ok = await vscode.debug.startDebugging(undefined, 'Cancel Config');
    cancelResult = ok;
    publish('cancelled');
    return ok;
  });
  vscode.commands.registerCommand('api.stop', async function () {
    await vscode.debug.stopDebugging(vscode.debug.activeDebugSession);
    publish('stopped');
    return 'stopped';
  });
  return {};
};
"#,
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.ext_commands.iter().any(|c| c.command == "api.start")
                && api_status_items(wb).starts_with("api:init")
        });
        assert!(
            ready,
            "extension host did not become ready; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );

        run_palette_command(cx, w, "Api Start");
        let started = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && api_status_items(wb).contains("|start=true")
                && api_status_items(wb).contains("|console=sent")
                && api_status_items(wb).contains("raw:Provider Config")
                && api_status_items(wb).contains("sub:--provider")
                && api_status_items(wb).contains("|to=")
                && api_status_items(wb).contains("initialize")
                && api_status_items(wb).contains("launch")
                && api_status_items(wb).contains("|from=")
                && api_status_items(wb).contains("res:initialize")
                && api_status_items(wb).contains("ev:stopped")
                && api_status_items(wb).contains("|flags=")
                && api_status_items(wb).contains("start;")
                && api_status_items(wb).contains("|custom=")
                && api_status_items(wb).contains("myCustomEvent:{\"answer\":42}")
                && api_status_items(wb).contains("|active=")
                && api_status_items(wb).contains("Provider Config")
                && wb.debug.output.iter().any(|line| line.contains("EXT_PART1PART2"))
                && wb.debug.output.iter().any(|line| line == "EXT_LINE")
        });
        assert!(
            started,
            "provider/tracker/console/custom event APIs did not complete: status={:?} ext={:?} output={:?} log={:?}",
            wb(&h, cx).debug.status,
            api_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output,
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        {
            let text = api_status_items(wb(&h, cx));
            assert!(text.contains("kind=ok"), "trigger kind export missing: {text}");
            assert!(
                text.contains("created:mock;") && text.contains("flags=created:mock;start;"),
                "tracker lifecycle missing: {text}"
            );
        }
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let launch = records
            .iter()
            .find(|record| record["event"] == "launch" && record["data"]["name"] == "Provider Config")
            .expect("Provider Config launch record");
        assert_eq!(
            launch["data"]["args"],
            serde_json::json!(["--provider", "--substituted=true"])
        );
        assert!(
            launch["data"]["program"]
                .as_str()
                .is_some_and(|program| program.ends_with("/main.rs") && !program.contains("${")),
            "provider substituted program missing: {launch:?}"
        );

        // A provider returning undefined cancels startDebugging (resolves false)
        // without launching an adapter.
        run_palette_command(cx, w, "Api Cancel");
        let cancelled = pump_until(cx, w, &h, timeout, |wb| {
            api_status_items(wb).contains("|cancel=false")
                && api_status_items(wb).contains("raw:Cancel Config")
        });
        assert!(
            cancelled,
            "provider cancellation did not resolve false: ext={:?} output={:?}",
            api_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert_eq!(
            records
                .iter()
                .filter(|record| record["event"] == "launch")
                .count(),
            1,
            "cancelled provider config must not launch: {records:?}"
        );

        // Stop triggers tracker onWillStopSession/dispose and active session change.
        run_palette_command(cx, w, "Api Stop");
        let stopped = pump_until(cx, w, &h, timeout, |wb| {
            !wb.debug.is_active()
                && api_status_items(wb).contains("|active=Provider Config,none")
                && api_status_items(wb).contains("stop;")
                && api_status_items(wb).contains("disposed;")
        });
        assert!(
            stopped,
            "tracker stop/active session events missing: ext={:?} output={:?}",
            api_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output
        );

        // debug.create_launch asks providers for configurations when launch.json
        // does not exist (dynamic trigger providers are skipped).
        let launch_path = dir.join(".vscode/launch.json");
        run_palette_command(cx, w, "Create launch.json");
        let provided = pump_until(cx, w, &h, timeout, |wb| {
            launch_path.exists()
                && std::fs::read_to_string(&launch_path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .is_some_and(|value| {
                        value["configurations"]
                            .as_array()
                            .is_some_and(|configs| {
                                configs.iter().any(|config| config["name"] == "Generated Config")
                            })
                    })
                && api_status_items(wb).contains("provide")
        });
        assert!(
            provided,
            "provideDebugConfigurations did not populate launch.json: exists={} content={:?} ext={:?} output={:?}",
            launch_path.exists(),
            std::fs::read_to_string(&launch_path).ok(),
            api_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output
        );
        let content = std::fs::read_to_string(&launch_path).unwrap();
        assert!(content.contains("Generated Config"), "{content}");
        assert!(!content.contains("Dynamic Config"), "{content}");
        assert!(
            !api_status_items(wb(&h, cx)).contains("provide-dynamic"),
            "dynamic provider should be skipped for initial launch.json creation: {:?}",
            api_status_items(wb(&h, cx))
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn workbench_f5_resolves_debug_configuration_providers() {
    use bucode::workbench::{DebugStatus, Overlay};

    let dir = temp_dir("f5-provider");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("f5-provider");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_dap.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(r#"{{ "bucode.debugAdapters": {{ "mock": ["python3", {script_json}] }} }}"#),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    let log_path = dir.join("f5-provider-dap.log");
    let log_string = log_path.display().to_string();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [
            {
                "name": "F5 Provider",
                "type": "mock",
                "request": "launch",
                "program": "${workspaceFolder}/main.rs",
                "args": ["--base", "${input:f5Note}"],
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true
            },
            {
                "name": "F5 Cancel",
                "type": "mock",
                "request": "launch",
                "program": "${workspaceFolder}/main.rs",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true
            }
        ],
        "inputs": [
            {
                "id": "f5Note",
                "type": "promptString",
                "description": "F5 Note",
                "default": "hello"
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();

    let ext_dir = dir.join(".bucode/extensions/f5prov");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "f5prov",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["*"],
            "contributes": {}
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
let status;
const notes = [];
function publish(label) {
  if (status) status.text = 'f5prov:' + label + '|' + notes.join(',');
}
exports.activate = function (context) {
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 5);
  status.text = 'f5prov:init';
  status.show();
  const provider = {
    resolveDebugConfiguration(folder, config, token) {
      const placeholder = Array.isArray(config.args) && config.args.includes('${input:f5Note}');
      notes.push('raw:' + String(config.name || '') + ':placeholder=' + placeholder);
      publish('provider');
      if (config.name === 'F5 Cancel') return undefined;
      config.args = (Array.isArray(config.args) ? config.args : []).concat(['--raw']);
      return config;
    },
    resolveDebugConfigurationWithSubstitutedVariables(folder, config, token) {
      const args = Array.isArray(config.args) ? config.args : [];
      const hello = args.includes('hello');
      const programResolved = typeof config.program === 'string' &&
        config.program.indexOf('${') < 0 &&
        config.program.endsWith('/main.rs');
      notes.push('sub:' + String(config.name || '') + ':hello=' + hello + ':program=' + programResolved);
      config.args = args.concat(['--subst:' + (hello ? 'hello' : 'missing') + ':' + programResolved]);
      publish('provider');
      return config;
    }
  };
  context.subscriptions.push(vscode.debug.registerDebugConfigurationProvider('mock', provider));
  return {};
};
"#,
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready && f5prov_status_items(wb).starts_with("f5prov:init")
        });
        assert!(
            ready,
            "extension host did not become ready; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );

        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let prompted = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Input(state) if state.title == "F5 Note")
                && f5prov_status_items(wb).contains("raw:F5 Provider:placeholder=true")
        });
        assert!(
            prompted,
            "F5 provider raw hook did not run before launch input prompt: overlay={:?} ext={:?} output={:?}",
            wb(&h, cx).overlay,
            f5prov_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output
        );
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let launched = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("F5 Provider")
                && f5prov_status_items(wb).contains("sub:F5 Provider:hello=true:program=true")
        });
        assert!(
            launched,
            "F5 launch did not run provider phases: status={:?} ext={:?} output={:?} log={:?}",
            wb(&h, cx).debug.status,
            f5prov_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output,
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let launch = records
            .iter()
            .find(|record| record["event"] == "launch")
            .expect("F5 launch record");
        assert_eq!(
            launch["data"]["args"],
            serde_json::json!(["--base", "hello", "--raw", "--subst:hello:true"])
        );
        assert!(
            launch["data"]["program"]
                .as_str()
                .is_some_and(|program| program.ends_with("/main.rs") && !program.contains("${")),
            "provider-substituted program missing: {launch:?}"
        );

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.is_active());

        let cancel_play = cx
            .element_bounds(w, "run-config-run-1")
            .expect("F5 Cancel play");
        cx.simulate_click(w, cancel_play.origin.x + 8.0, cancel_play.origin.y + 8.0);
        cx.draw(w);
        let cancelled = pump_until(cx, w, &h, timeout, |wb| {
            !wb.debug.is_active()
                && wb
                    .status_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("Debug configuration was cancelled"))
                && f5prov_status_items(wb).contains("raw:F5 Cancel:placeholder=false")
        });
        assert!(
            cancelled,
            "F5 provider cancellation did not stop launch: status={:?} ext={:?} output={:?}",
            wb(&h, cx).status_message,
            f5prov_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert_eq!(
            records.iter().filter(|record| record["event"] == "launch").count(),
            1,
            "cancelled F5 provider config must not launch: {records:?}"
        );
    });

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_debug_adapter_descriptor_factory_executable_and_compound_children() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("descriptor-factory");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("descriptor-factory");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    // Deliberately do not configure bucode.debugAdapters: the extension's
    // descriptor factory must supply the executable.
    std::fs::write(cfg.join("User/settings.json"), "{}").unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_dap.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    let log_path = dir.join("descriptor-dap.log");
    let log_string = log_path.display().to_string();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [
            {
                "name": "Descriptor Config",
                "type": "mock",
                "request": "launch",
                "program": "${workspaceFolder}/main.rs",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true
            },
            {
                "name": "Descriptor Child",
                "type": "mock",
                "request": "launch",
                "program": "${workspaceFolder}/main.rs",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true
            }
        ],
        "compounds": [
            {
                "name": "Descriptor Both",
                "configurations": ["Descriptor Config", "Descriptor Child"],
                "stopAll": true
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();

    let ext_dir = dir.join(".bucode/extensions/descfactory");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "descfactory",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["*"],
            "contributes": {}
        }"#,
    )
    .unwrap();
    let js = r#"
const vscode = require('vscode');
let status;
const notes = [];
function publish(label) {
  if (status) status.text = 'desc:' + label + '|' + notes.join(',');
}
exports.activate = function (context) {
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 5);
  status.text = 'desc:init';
  status.show();
  context.subscriptions.push(vscode.debug.registerDebugAdapterDescriptorFactory('mock', {
    createDebugAdapterDescriptor(session, executable) {
      const program = session.configuration && typeof session.configuration.program === 'string'
        ? session.configuration.program
        : '';
      const programResolved = program.endsWith('/main.rs') && program.indexOf('${') < 0;
      notes.push(
        'create:' + session.type + ':' + session.name +
        ':' + (session.workspaceFolder ? 'folder' : 'nofolder') +
        ':program=' + programResolved +
        ':exe=' + (executable && executable.command ? executable.command : 'none') +
        ':api=' + (typeof vscode.DebugAdapterExecutable === 'function' ? 'ok' : 'bad')
      );
      publish('factory');
      return new vscode.DebugAdapterExecutable('python3', [__SCRIPT__], {
        cwd: session.workspaceFolder ? session.workspaceFolder.uri.fsPath : undefined,
        env: { DESC_ENV: 'factory-value' }
      });
    }
  }));
  return {};
};
"#.replace("__SCRIPT__", &script_json);
    std::fs::write(ext_dir.join("extension.js"), js).unwrap();

    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready && desc_status_items(wb).starts_with("desc:init")
        });
        assert!(
            ready,
            "extension host did not become ready; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );

        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let started = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("Descriptor Config")
                && desc_status_items(wb).contains(
                    "create:mock:Descriptor Config:folder:program=true:exe=none:api=ok",
                )
        });
        assert!(
            started,
            "descriptor factory did not start adapter: status={:?} ext={:?} output={:?} log={:?}",
            wb(&h, cx).debug.status,
            desc_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output,
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert_eq!(
            records.iter().filter(|record| record["event"] == "launch").count(),
            1
        );
        assert!(
            records.iter().any(|record| {
                record["event"] == "started" && record["data"]["descEnv"] == "factory-value"
            }),
            "descriptor executable env did not reach adapter: {records:?}"
        );

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.is_active());

        // Compound launches resolve a descriptor for the primary and each child.
        cx.draw(w);
        let compound_play = cx
            .element_bounds(w, "run-config-run-2")
            .expect("compound play");
        cx.simulate_click(w, compound_play.origin.x + 8.0, compound_play.origin.y + 8.0);
        cx.draw(w);
        let compound = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.is_paused()
                && wb.debug.session_name.as_deref() == Some("Descriptor Both")
                && wb.debug.compound_children.len() == 1
                && wb.debug.compound_children[0].name == "Descriptor Child"
                && wb.debug.compound_children[0].status == DebugStatus::Paused
                && desc_status_items(wb).contains(
                    "create:mock:Descriptor Child:folder:program=true:exe=none:api=ok",
                )
                && desc_status_items(wb).matches("create:mock:").count() >= 3
        });
        assert!(
            compound,
            "compound descriptor resolution failed: status={:?} children={:?} ext={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx)
                .debug
                .compound_children
                .iter()
                .map(|child| (child.name.clone(), child.status))
                .collect::<Vec<_>>(),
            desc_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert_eq!(
            records.iter().filter(|record| record["event"] == "launch").count(),
            3,
            "primary + single + compound primary/child launches expected: {records:?}"
        );

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop compound");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(wb(&h, cx).debug.compound_children.is_empty());
        assert!(!wb(&h, cx).debug.is_active());
    });

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_inline_source_breakpoints_sync_columns_with_core_and_dap() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("inline-source-bp");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let canonical_file = file.canonicalize().unwrap();
    let cfg = temp_config("inline-source-bp");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_dap.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(r#"{{ "bucode.debugAdapters": {{ "mock": ["python3", {script_json}] }} }}"#),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    let log_path = dir.join("inline-dap.log");
    let log_string = log_path.display().to_string();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [{
            "name": "Mock Debug",
            "type": "mock",
            "request": "launch",
            "program": "${file}",
            "env": { "MOCK_DAP_LOG": log_string },
            "stopOnEntry": true
        }]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let ext_dir = dir.join(".bucode/extensions/inlinebp");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "inlinebp",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [
                    { "command": "inline.add", "title": "Inline Add" },
                    { "command": "inline.remove", "title": "Inline Remove" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
let status;
let added;
function publish(label) {
  if (!status) return;
  const bp = vscode.debug.breakpoints[0];
  const desc = bp && bp.location
    ? bp.location.range.start.line + ':' + bp.location.range.start.character + ':' + bp.verified + ':' + bp.id
    : 'none';
  status.text = 'inlinebp:' + label + ':' + desc;
}
exports.activate = function () {
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 5);
  status.text = 'inlinebp:init';
  status.show();
  vscode.debug.onDidChangeBreakpoints(function (event) {
    if (event.added.length) added = event.added[0];
    publish(event.removed.length ? 'removed' : event.added.length ? 'added' : 'changed');
  });
  vscode.commands.registerCommand('inline.add', function () {
    const root = vscode.workspace.rootPath;
    added = new vscode.SourceBreakpoint(
      new vscode.Location(vscode.Uri.file(root + '/main.rs'), new vscode.Range(4, 6, 4, 6)),
      true
    );
    vscode.debug.addBreakpoints([added]);
    publish('add-called');
    return added.id;
  });
  vscode.commands.registerCommand('inline.remove', function () {
    const targets = vscode.debug.breakpoints.slice();
    vscode.debug.removeBreakpoints(targets);
    publish('remove-called');
    return targets.length;
  });
  return {};
};
"#,
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.ext_commands.iter().any(|c| c.command == "inline.add")
                && wb
                    .ext_status_items
                    .values()
                    .any(|item| item.text == "inlinebp:init")
        });
        assert!(
            ready,
            "extension host did not become ready; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );

        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.supports_config_done
        });
        assert!(
            paused,
            "debug session did not start: status={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.output
        );

        run_palette_command(cx, w, "Inline Add");
        let added = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .breakpoints
                .at_position(&canonical_file, 4, Some(6))
                .is_some_and(|bp| bp.enabled && bp.verified)
                && inline_status_items(wb)
                    .contains(&format!(
                        "4:6:true:{}:4:6",
                        canonical_file.to_string_lossy()
                    ))
        });
        assert!(
            added,
            "inline SourceBreakpoint did not sync/verify: bps={:?} ext={:?} output={:?}",
            wb(&h, cx).debug.breakpoints.all(),
            inline_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let request = records
            .iter()
            .rev()
            .find(|record| record["event"] == "setBreakpoints")
            .expect("setBreakpoints request");
        assert_eq!(
            request["data"]["breakpoints"],
            serde_json::json!([{ "line": 5, "column": 7 }])
        );

        run_palette_command(cx, w, "Inline Remove");
        let removed = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.breakpoints.is_empty()
                && inline_status_items(wb).contains("inlinebp:removed:none")
        });
        assert!(
            removed,
            "inline breakpoint removal did not sync: bps={:?} ext={:?} output={:?}",
            wb(&h, cx).debug.breakpoints.all(),
            inline_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let request = records
            .iter()
            .rev()
            .find(|record| record["event"] == "setBreakpoints")
            .expect("empty setBreakpoints request");
        assert_eq!(request["data"]["breakpoints"], serde_json::json!([]));

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.is_active());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_debug_adapter_descriptor_factory_server_tcp() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use bucode::workbench::DebugStatus;

    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!(
            "SKIP extension_debug_adapter_descriptor_factory_server_tcp: python3 is not available on PATH"
        );
        return;
    }

    let dir = temp_dir("descriptor-server");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("descriptor-server");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(cfg.join("User/settings.json"), "{}").unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_dap.py");

    let mut server_child = ChildGuard::new(
        Command::new("python3")
            .arg(&script)
            .arg("--tcp")
            .arg("0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn TCP mock DAP server"),
    );
    let stdout = server_child.child.stdout.take().expect("server stdout");
    let (line_tx, line_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let result = reader.read_line(&mut line).map(|_| line);
        let _ = line_tx.send(result);
    });
    let received = line_rx.recv_timeout(std::time::Duration::from_secs(10));
    if received.is_err() {
        // Unblock the reader thread before joining it.
        let _ = server_child.child.kill();
    }
    let _ = reader.join();
    let port_line = received
        .unwrap_or_else(|_| {
            panic!("timed out after 10s waiting for mock DAP TCP server PORT line")
        })
        .unwrap_or_else(|error| panic!("failed to read mock DAP TCP server port: {error}"));
    let port: u16 = port_line
        .trim()
        .strip_prefix("PORT ")
        .unwrap_or_else(|| {
            panic!("expected 'PORT <n>' from mock DAP TCP server, got {port_line:?}")
        })
        .parse()
        .unwrap_or_else(|error| {
            panic!("invalid PORT line from mock DAP TCP server ({port_line:?}): {error}")
        });

    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [{
            "name": "Descriptor Server",
            "type": "mock",
            "request": "launch",
            "program": "${workspaceFolder}/main.rs",
            "stopOnEntry": true
        }]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();

    let ext_dir = dir.join(".bucode/extensions/srvfactory");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "srvfactory",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["*"],
            "contributes": {}
        }"#,
    )
    .unwrap();
    let js = r#"
const vscode = require('vscode');
let status;
const notes = [];
function publish(label) {
  if (status) status.text = 'srv:' + label + '|' + notes.join(',');
}
exports.activate = function (context) {
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 5);
  status.text = 'srv:init';
  status.show();
  context.subscriptions.push(vscode.debug.registerDebugAdapterDescriptorFactory('mock', {
    createDebugAdapterDescriptor(session, executable) {
      const program = session.configuration && typeof session.configuration.program === 'string'
        ? session.configuration.program
        : '';
      notes.push(
        'create:' + session.type + ':' + session.name +
        ':' + (session.workspaceFolder ? 'folder' : 'nofolder') +
        ':program=' + (program.endsWith('/main.rs') && program.indexOf('${') < 0) +
        ':exe=' + (executable && executable.command ? executable.command : 'none') +
        ':api=' + (typeof vscode.DebugAdapterServer === 'function' ? 'ok' : 'bad')
      );
      publish('factory');
      return new vscode.DebugAdapterServer(__PORT__, '127.0.0.1');
    }
  }));
  return {};
};
"#.replace("__PORT__", &port.to_string());
    std::fs::write(ext_dir.join("extension.js"), js).unwrap();

    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready && srv_status_items(wb).starts_with("srv:init")
        });
        assert!(
            ready,
            "extension host did not become ready; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );

        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let connected = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("Descriptor Server")
                && !wb.debug.stack.is_empty()
                && srv_status_items(wb).contains(
                    "create:mock:Descriptor Server:folder:program=true:exe=none:api=ok",
                )
        });
        assert!(
            connected,
            "TCP DebugAdapterServer session did not connect/pause: status={:?} ext={:?} output={:?}",
            wb(&h, cx).debug.status,
            srv_status_items(wb(&h, cx)),
            wb(&h, cx).debug.output
        );
        assert!(
            wb(&h, cx).debug.threads.iter().any(|t| t.name == "Main Thread"),
            "threads were not loaded over TCP: {:?}",
            wb(&h, cx).debug.threads
        );
        assert_eq!(
            wb(&h, cx).debug.stack[0].source.as_deref(),
            Some(file.canonicalize().unwrap().as_path())
        );

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.is_active());
    });

    drop(server_child);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}
