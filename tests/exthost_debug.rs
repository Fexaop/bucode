// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// End-to-end test bridging the Bun extension host's `vscode.debug` shim to
// bucode's core DAP debugger: breakpoint sync, start/stop requests and session
// lifecycle events, driven through extension commands in a headless workbench.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use blenderui::prelude::*;
use bucode::workbench::{LINE_H, TEXT_PAD, Workbench};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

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
    dir
}

fn open_with_config(
    cx: &mut App,
    initial: Option<&Path>,
    config: &Path,
) -> WindowHandle<Workbench> {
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
                    "cwd": "${workspaceFolder}"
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
