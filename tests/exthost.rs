// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// End-to-end tests for the Bun extension host: real Bun process, embedded
// host/shim extraction, JSON-lines protocol and fixture extensions written to
// temporary directories.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use bucode::services::exthost::{
    ActiveEditorSnapshot, CommandContribution, ExtEdit, ExtHostEvent, ExtHostMessage, ExtPosition,
    ExtensionHost, ExtensionHostOptions, ExtensionInfo,
};
use serde_json::{Value, json};

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_root(name: &str) -> PathBuf {
    let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "bucode-exthost-test-{}-{}-{}",
        name,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_extension(
    extensions_dir: &Path,
    folder: &str,
    package_json: &Value,
    main_file: &str,
    main_source: &str,
) -> PathBuf {
    let dir = extensions_dir.join(folder);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("package.json"),
        format!("{}\n", serde_json::to_string_pretty(package_json).unwrap()),
    )
    .unwrap();
    let main_path = dir.join(main_file);
    if let Some(parent) = main_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&main_path, main_source).unwrap();
    dir
}

fn sample_package() -> Value {
    json!({
        "name": "sample-ext",
        "publisher": "acme",
        "version": "0.1.0",
        "main": "./extension.js",
        "activationEvents": ["onCommand:sample.hello"],
        "contributes": {
            "commands": [
                { "command": "sample.hello", "title": "Hello" }
            ]
        }
    })
}

fn sample_source() -> &'static str {
    r#"
const vscode = require('vscode');

exports.activate = function () {
  vscode.commands.registerCommand('sample.hello', async function () {
    vscode.window.showInformationMessage('hello from extension');
    const item = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 100);
    item.text = '$(sparkle) 1';
    item.show();
    await vscode.window.activeTextEditor.edit(function (edit) {
      edit.insert(new vscode.Position(0, 0), 'X');
    });
    return 'done';
  });
  return {};
};
"#
}

struct HostHarness {
    host: ExtensionHost,
    rx: Receiver<ExtHostEvent>,
    events: Vec<ExtHostEvent>,
}

impl HostHarness {
    fn start(options: ExtensionHostOptions) -> HostHarness {
        let (tx, rx) = channel::<ExtHostEvent>();
        let host = ExtensionHost::start(
            options,
            Arc::new(move |event| {
                let _ = tx.send(event);
            }),
        )
        .expect("extension host should start");
        HostHarness {
            host,
            rx,
            events: Vec::new(),
        }
    }

    fn wait_for<F>(&mut self, timeout: Duration, mut predicate: F) -> Option<ExtHostEvent>
    where
        F: FnMut(&ExtHostEvent) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pos) = self.events.iter().position(&mut predicate) {
                let event = self.events.remove(pos);
                return Some(event);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match self.rx.recv_timeout(remaining) {
                Ok(event) => self.events.push(event),
                Err(_) => return None,
            }
        }
    }

    fn wait_ready(&mut self, timeout: Duration) -> (Vec<ExtensionInfo>, Vec<CommandContribution>) {
        let event = self
            .wait_for(timeout, |e| matches!(e, ExtHostEvent::Ready { .. }))
            .unwrap_or_else(|| {
                panic!(
                    "timed out waiting for Ready; buffered events: {:?}",
                    self.events
                )
            });
        match event {
            ExtHostEvent::Ready {
                extensions,
                commands,
            } => (extensions, commands),
            other => unreachable!("unexpected event: {other:?}"),
        }
    }

    fn shutdown_and_wait(&mut self, timeout: Duration) -> Option<i32> {
        self.host.shutdown();
        let event = self.wait_for(timeout, |e| matches!(e, ExtHostEvent::Exited { .. }));
        match event {
            Some(ExtHostEvent::Exited { code }) => code,
            other => panic!("expected Exited, got {other:?} (buffered: {:?})", self.events),
        }
    }
}

fn command_exists(commands: &[CommandContribution], id: &str) -> Option<CommandContribution> {
    commands.iter().find(|c| c.command == id).cloned()
}

fn process_gone(pid: u32) -> bool {
    let stat = Path::new("/proc").join(pid.to_string());
    if !stat.exists() {
        return true;
    }
    // A zombie would still have a /proc entry; wait briefly for the kernel to
    // drop it after wait() even though it is normally synchronous.
    let deadline = Instant::now() + Duration::from_millis(1000);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        if !stat.exists() {
            return true;
        }
    }
    false
}

#[test]
fn host_runs_fixture_extension_end_to_end() {
    let root = temp_root("e2e");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write_extension(
        &extensions_dir,
        "sample",
        &sample_package(),
        "extension.js",
        sample_source(),
    );

    let options = ExtensionHostOptions {
        extensions_dir: Some(extensions_dir.clone()),
        workspace_root: Some(workspace.clone()),
        settings: json!({ "sample.greeting": "hi" }),
        ..Default::default()
    };
    let mut h = HostHarness::start(options);
    let timeout = Duration::from_secs(10);

    let (extensions, commands) = h.wait_ready(timeout);
    assert_eq!(extensions.len(), 1, "extensions: {extensions:?}");
    assert_eq!(extensions[0].id, "acme.sample-ext");
    assert_eq!(extensions[0].name, "sample-ext");
    assert_eq!(extensions[0].version, "0.1.0");
    assert_eq!(extensions[0].path, extensions_dir.join("sample"));
    assert_eq!(extensions[0].main, "./extension.js");
    let hello = command_exists(&commands, "sample.hello")
        .unwrap_or_else(|| panic!("sample.hello missing from {commands:?}"));
    assert_eq!(hello.title, "Hello");
    assert_eq!(hello.extension.as_deref(), Some("acme.sample-ext"));

    let active_path = workspace.join("hello.txt");
    assert!(h.host.set_active_editor(Some(ActiveEditorSnapshot::new(
        &active_path,
        "plaintext",
        "abc",
    ))));
    assert!(h.host.execute_command("sample.hello", 101));

    let mut message: Option<(String, String)> = None;
    let mut status: Option<(String, bool)> = None;
    let mut applied: Option<(i64, PathBuf, Vec<ExtEdit>)> = None;
    let mut result: Option<(i64, bool, Option<String>)> = None;
    let deadline = Instant::now() + timeout;

    while (message.is_none() || status.is_none() || applied.is_none() || result.is_none())
        && Instant::now() < deadline
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = match h.rx.recv_timeout(remaining) {
            Ok(event) => event,
            Err(_) => break,
        };
        match event {
            ExtHostEvent::Message { level, text } => {
                message = Some((level, text));
            }
            ExtHostEvent::StatusBar {
                text, visible, id, ..
            } => {
                if visible {
                    assert!(!id.is_empty());
                    status = Some((text, visible));
                }
            }
            ExtHostEvent::ApplyEdits {
                request_id,
                path,
                edits,
            } => {
                assert!(h.host.ack_edit(request_id, true));
                applied = Some((request_id, path, edits));
            }
            ExtHostEvent::CommandResult {
                request_id,
                ok,
                error,
            } => {
                result = Some((request_id, ok, error));
            }
            other => h.events.push(other),
        }
    }

    assert_eq!(
        message,
        Some(("info".to_string(), "hello from extension".to_string()))
    );
    assert_eq!(status, Some(("$(sparkle) 1".to_string(), true)));
    let (edit_req, edit_path, edits) = applied.expect("ApplyEdits event should arrive");
    assert!(edit_req > 0);
    assert_eq!(edit_path, active_path);
    assert_eq!(
        edits,
        vec![ExtEdit {
            start: ExtPosition::new(0, 0),
            end: ExtPosition::new(0, 0),
            text: "X".to_string(),
        }]
    );
    assert_eq!(result, Some((101, true, None)));

    let pid = h.host.pid().expect("host should have a pid");
    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0), "Bun host should exit cleanly");
    assert!(!h.host.is_running());
    assert!(
        process_gone(pid),
        "process {pid} should be reaped after shutdown (no zombie)"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn activation_error_extension_does_not_kill_host() {
    let root = temp_root("activation-error");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    write_extension(
        &extensions_dir,
        "broken",
        &json!({
            "name": "broken-ext",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [{ "command": "broken.run", "title": "Run broken" }]
            }
        }),
        "index.js",
        "throw new Error('boom while loading');\n",
    );
    // This one activates eagerly too and must still work.
    write_extension(
        &extensions_dir,
        "sample",
        &sample_package(),
        "extension.js",
        sample_source(),
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (_extensions, commands) = h.wait_ready(timeout);
    assert!(command_exists(&commands, "sample.hello").is_some());
    assert!(command_exists(&commands, "broken.run").is_some());

    let log = h
        .wait_for(timeout, |e| match e {
            ExtHostEvent::Log { message } => {
                message.contains("broken-ext") && message.contains("activation failed")
            }
            _ => false,
        })
        .expect("activation failure should be reported as a Log event");
    match log {
        ExtHostEvent::Log { message } => assert!(message.contains("boom while loading"), "{message}"),
        _ => unreachable!(),
    }

    // The host is alive: an unknown command returns a failure result.
    assert!(h.host.execute_command("no.such.command", 7));
    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 7, .. })
        })
        .expect("host should answer commands after a failed activation");
    match result {
        ExtHostEvent::CommandResult {
            request_id,
            ok,
            error,
        } => {
            assert_eq!(request_id, 7);
            assert!(!ok);
            let error = error.unwrap_or_default();
            assert!(error.contains("no.such.command"), "error: {error}");
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    // And a working command in another extension still runs.
    let active_path = workspace.join("note.txt");
    h.host
        .set_active_editor(Some(ActiveEditorSnapshot::new(&active_path, "plaintext", "abc")));
    assert!(h.host.execute_command("sample.hello", 8));
    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 8, .. })
        })
        .expect("sample.hello should succeed alongside a broken extension");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => {
            assert!(ok, "sample.hello failed: {error:?}");
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn missing_bun_returns_clear_error() {
    let root = temp_root("missing-bun");
    let extensions_dir = root.join("extensions");
    fs::create_dir_all(&extensions_dir).unwrap();
    let options = ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        bun: Some(root.join("no-such-bun-binary").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let (tx, _rx) = channel::<ExtHostEvent>();
    let result = ExtensionHost::start(
        options,
        Arc::new(move |event| {
            let _ = tx.send(event);
        }),
    );
    match result {
        Ok(_) => panic!("start must fail when the bun executable is missing"),
        Err(err) => {
            assert!(
                err.contains("failed to start extension host"),
                "unexpected error: {err}"
            );
            assert!(err.contains("no-such-bun-binary"), "error: {err}");
        }
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn configuration_documents_and_event_emitter_work() {
    let root = temp_root("config");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  const emitter = new vscode.EventEmitter();
  let total = 0;
  const sub = emitter.event(function (value) { total += value; });
  emitter.fire(2);
  emitter.fire(3);

  const openedSub = vscode.workspace.onDidOpenTextDocument(function (doc) {
    vscode.window.showInformationMessage(
      'opened:' + doc.uri.scheme + ':' + doc.uri.fsPath + ':' + doc.lineAt(0).text + ':' + doc.lineCount
    );
  });
  const changedSub = vscode.workspace.onDidChangeTextDocument(function (event) {
    vscode.window.showInformationMessage(
      'changed:' + event.document.getText() + ':' + event.document.lineCount + ':' + event.document.languageId + ':' + event.document.version
    );
  });

  vscode.commands.registerCommand('sample.config', function () {
    const cfg = vscode.workspace.getConfiguration('sample');
    const greeting = cfg.get('greeting', 'none');
    const nested = vscode.workspace.getConfiguration('sample').get('nested.flag', false);
    const top = vscode.workspace.getConfiguration().get('editor.tabSize', 0);
    const missing = cfg.get('missing', 'fallback');
    const rootPath = String(vscode.workspace.rootPath);
    const folder = vscode.workspace.workspaceFolders[0].uri.fsPath;
    vscode.window.showInformationMessage(
      'config:' + greeting + ':' + nested + ':' + top + ':' + missing + ':' + total + ':' + rootPath + ':' + folder
    );
    return { ok: true };
  });
  return {};
};
"#;

    write_extension(
        &extensions_dir,
        "config",
        &json!({
            "name": "config-ext",
            "version": "0.2.0",
            "main": "index.js",
            "activationEvents": ["onStartupFinished"],
            "contributes": { "commands": [{ "command": "sample.config", "title": "Config" }] }
        }),
        "index.js",
        source,
    );

    let settings = json!({
        "sample.greeting": "hello",
        "sample.nested": { "flag": true },
        "editor.tabSize": 4
    });
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        settings,
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (_extensions, commands) = h.wait_ready(timeout);
    assert!(command_exists(&commands, "sample.config").is_some());

    assert!(h.host.execute_command("sample.config", 21));
    let expected_config = format!(
        "config:hello:true:4:fallback:5:{}:{}",
        workspace.display(),
        workspace.display()
    );
    let message = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("config:"))
        })
        .expect("config command should report settings");
    match message {
        ExtHostEvent::Message { level, text } => {
            assert_eq!(level, "info");
            assert_eq!(text, expected_config);
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 21, .. })
        })
        .expect("config command should finish");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }

    // Document open + change events.
    let doc_path = workspace.join("sample.rs");
    assert!(h.host.did_open(&doc_path, "rust", "fn main() {}\nline2", 1));
    let opened = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("opened:"))
        })
        .expect("did_open should fire onDidOpenTextDocument");
    match opened {
        ExtHostEvent::Message { text, .. } => {
            assert_eq!(
                text,
                format!(
                    "opened:file:{}:fn main() {{}}:2",
                    doc_path.display()
                )
            );
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    assert!(h.host.did_change(&doc_path, "a\nb\n", 2));
    let changed = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("changed:"))
        })
        .expect("did_change should fire onDidChangeTextDocument");
    match changed {
        ExtHostEvent::Message { text, .. } => {
            assert_eq!(text, "changed:a\nb\n:3:rust:2");
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn update_settings_is_visible_to_get_configuration() {
    let root = temp_root("update-settings");
    let extensions_dir = root.join("extensions");
    fs::create_dir_all(&extensions_dir).unwrap();

    let source = r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('sample.read', function () {
    const value = vscode.workspace.getConfiguration('sample').get('value', 'unset');
    vscode.window.showInformationMessage('value=' + value);
  });
};
"#;
    write_extension(
        &extensions_dir,
        "reader",
        &json!({
            "name": "reader-ext",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onCommand:sample.read"],
            "contributes": { "commands": [{ "command": "sample.read", "title": "Read" }] }
        }),
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        settings: json!({ "sample.value": "first" }),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    assert!(h.host.execute_command("sample.read", 1));
    let first = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("value="))
        })
        .expect("first read should reply");
    match first {
        ExtHostEvent::Message { text, .. } => assert_eq!(text, "value=first"),
        other => unreachable!("unexpected: {other:?}"),
    }
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 1, .. })
    });

    assert!(h.host.update_settings(json!({ "sample.value": "second" })));
    assert!(h.host.execute_command("sample.read", 2));
    let second = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("value="))
        })
        .expect("second read should reply");
    match second {
        ExtHostEvent::Message { text, .. } => assert_eq!(text, "value=second"),
        other => unreachable!("unexpected: {other:?}"),
    }
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 2, .. })
    });

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn default_extensions_dirs_include_workspace_local_dir() {
    let workspace = PathBuf::from("/tmp/bucode-ws-example");
    let dirs = ExtensionHost::default_extensions_dirs(Some(&workspace));
    assert!(
        dirs.iter().any(|d| d.ends_with(Path::new(".bucode/extensions"))),
        "dirs: {dirs:?}"
    );
    assert!(
        dirs.iter()
            .any(|d| d.ends_with(Path::new("extensions")) && !d.starts_with(&workspace)),
        "dirs: {dirs:?}"
    );
    assert_eq!(ExtensionHost::default_extensions_dirs(None).len(), 1);
}

#[test]
fn send_serializes_messages_for_protocol() {
    // The enum serialization is part of the stdin protocol contract.
    let value = serde_json::to_value(ExtHostMessage::AckEdit { id: 3, ok: true }).unwrap();
    assert_eq!(value, json!({ "type": "ackEdit", "id": 3, "ok": true }));
    let value = serde_json::to_value(ExtHostMessage::DidChange {
        path: PathBuf::from("/tmp/a"),
        text: "x".into(),
        version: 4,
    })
    .unwrap();
    assert_eq!(
        value,
        json!({ "type": "didChange", "path": "/tmp/a", "text": "x", "version": 4 })
    );
}

#[test]
fn diagnostics_workspace_fs_and_extensions_api_work() {
    let root = temp_root("api");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');
const fs = require('fs');
const path = require('path');

exports.activate = function (context) {
  context.subscriptions.push(vscode.commands.registerCommand('sample.tools', async () => {
    const root = vscode.workspace.rootPath;
    const uri = vscode.Uri.file(path.join(root, 'created.txt'));
    await vscode.workspace.fs.writeFile(uri, Buffer.from('hello-fs'));
    const bytes = await vscode.workspace.fs.readFile(uri);
    const stat = await vscode.workspace.fs.stat(uri);
    const entries = await vscode.workspace.fs.readDirectory(vscode.Uri.file(root));
    const doc = await vscode.workspace.openTextDocument(uri);
    const diskPath = path.join(root, 'disk.txt');
    fs.writeFileSync(diskPath, 'disk-text');
    const diskDoc = await vscode.workspace.openTextDocument(vscode.Uri.file(diskPath));
    const coll = vscode.languages.createDiagnosticCollection('demo');
    coll.set(doc.uri, [
      new vscode.Diagnostic(new vscode.Range(0, 0, 0, 5), 'bad word', vscode.DiagnosticSeverity.Warning)
    ]);
    const found = await vscode.workspace.findFiles('**/*.txt');
    const ext = vscode.extensions.getExtension('acme.tools');
    const active = vscode.window.activeTextEditor;
    vscode.window.showInformationMessage(
      'tools:' + Buffer.from(bytes).toString() + ':' + stat.size + ':' + entries.length + ':' +
      doc.getText() + ':' + diskDoc.getText() + ':' + found.length + ':' +
      (ext ? ext.id : 'none') + ':' + (active ? active.document.getText() : 'no-editor') + ':' +
      (vscode.workspace.textDocuments.length >= 1) + ':' + vscode.extensions.all.length
    );
    await vscode.commands.executeCommand('vscode.openWith', vscode.Uri.file(diskPath), 'default');
    await vscode.workspace.getConfiguration('sample').update('value', 'updated');
    await vscode.workspace.getConfiguration('sample').update(
      'workspaceSetting', 'ws', vscode.ConfigurationTarget.Workspace
    );
  }));
  return {};
};
"#;
    write_extension(
        &extensions_dir,
        "tools",
        &json!({
            "name": "tools",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onCommand:sample.tools"],
            "contributes": { "commands": [{ "command": "sample.tools", "title": "Tools" }] }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        settings: json!({ "sample.value": "initial" }),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    let active_path = workspace.join("sample.txt");
    assert!(h.host.set_active_editor(Some(ActiveEditorSnapshot::new(
        &active_path,
        "plaintext",
        "hello",
    ))));
    assert!(h.host.execute_command("sample.tools", 31));

    let message = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("tools:"))
        })
        .unwrap_or_else(|| panic!("tools command should report its results; events: {:?}", h.events));
    match message {
        ExtHostEvent::Message { level, text } => {
            assert_eq!(level, "info");
            assert_eq!(
                text,
                format!(
                    "tools:hello-fs:8:1:hello-fs:disk-text:2:acme.tools:hello:true:{}",
                    1
                ),
                "text={text}"
            );
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    let diag = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::Diagnostics { .. }))
        .expect("diagnostics event should arrive");
    match diag {
        ExtHostEvent::Diagnostics { path, diagnostics } => {
            assert_eq!(path, workspace.join("created.txt"));
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(diagnostics[0].severity, 1);
            assert_eq!(diagnostics[0].message, "bad word");
            assert_eq!(diagnostics[0].start.line, 0);
            assert_eq!(diagnostics[0].end.character, 5);
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    let update = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::SettingUpdate { .. }))
        .expect("configuration.update should notify the workbench");
    match update {
        ExtHostEvent::SettingUpdate { key, value, target } => {
            assert_eq!(key, "sample.value");
            assert_eq!(value, json!("updated"));
            assert_eq!(target, None);
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let ws_update = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::SettingUpdate { .. })
        })
        .expect("workspace configuration.update should notify the workbench");
    match ws_update {
        ExtHostEvent::SettingUpdate { key, value, target } => {
            assert_eq!(key, "sample.workspaceSetting");
            assert_eq!(value, json!("ws"));
            assert_eq!(target, Some(2));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let opened = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::OpenDocument { .. }))
        .expect("vscode.openWith should emit OpenDocument instead of failing");
    match opened {
        ExtHostEvent::OpenDocument { path } => {
            assert_eq!(path, workspace.join("disk.txt"));
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 31, .. })
        })
        .expect("command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(fs::read_to_string(workspace.join("created.txt")).unwrap(), "hello-fs");
    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn disabled_extensions_are_listed_without_commands_or_activation() {
    let root = temp_root("disabled-ext");
    let extensions_dir = root.join("extensions");
    fs::create_dir_all(&extensions_dir).unwrap();
    write_extension(
        &extensions_dir,
        "sample",
        &sample_package(),
        "extension.js",
        sample_source(),
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        disabled_extensions: vec!["acme.sample-ext".to_string()],
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, commands) = h.wait_ready(timeout);
    assert_eq!(extensions.len(), 1);
    assert!(!extensions[0].enabled, "extension should be marked disabled");
    assert!(extensions[0].display_name.is_empty() || extensions[0].display_name == "sample-ext");
    assert!(
        command_exists(&commands, "sample.hello").is_none(),
        "disabled extension commands must not be contributed: {commands:?}"
    );
    assert!(h.host.execute_command("sample.hello", 5));
    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 5, .. })
        })
        .expect("disabled command should return a failure result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => {
            assert!(!ok);
            assert!(error.unwrap_or_default().contains("sample.hello"));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let activated = h.wait_for(Duration::from_millis(250), |e| match e {
        ExtHostEvent::Log { message } => message.contains("activated"),
        _ => false,
    });
    assert!(activated.is_none(), "disabled extension must not activate");
    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}
