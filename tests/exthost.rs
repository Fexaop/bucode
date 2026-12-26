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
fn language_providers_activate_on_language_and_normalize_results() {
    let root = temp_root("providers");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');

exports.activate = function (context) {
  const selector = { language: 'python', scheme: 'file' };
  context.subscriptions.push(vscode.languages.registerCompletionItemProvider(selector, {
    provideCompletionItems(document, position) {
      const before = document.getText(new vscode.Range(new vscode.Position(position.line, 0), position));
      return new vscode.CompletionList([
        new vscode.CompletionItem('print', vscode.CompletionItemKind.Function),
        {
          label: 'provider:' + document.languageId + ':' + document.version + ':' + before,
          insertText: 'provider',
          documentation: new vscode.MarkdownString('docs for provider'),
        },
      ], false);
    },
  }));
  context.subscriptions.push(vscode.languages.registerHoverProvider(selector, {
    async provideHover(document, position) {
      return new vscode.Hover(
        new vscode.MarkdownString('**hover** at ' + position.line + ':' + position.character),
        new vscode.Range(position, position)
      );
    },
  }));
  context.subscriptions.push(vscode.languages.registerDefinitionProvider(selector, {
    provideDefinition(document) {
      return new vscode.Location(
        vscode.Uri.file(document.fileName + '.def'),
        new vscode.Range(1, 2, 1, 5)
      );
    },
  }));
  context.subscriptions.push(vscode.languages.registerReferenceProvider(selector, {
    provideReferences() {
      return [
        new vscode.Location(vscode.Uri.file('/tmp/a.py'), new vscode.Range(0, 0, 0, 3)),
        new vscode.Location(vscode.Uri.file('/tmp/b.py'), new vscode.Range(2, 1, 2, 4)),
      ];
    },
  }));
  context.subscriptions.push(vscode.languages.registerDocumentSymbolProvider(selector, {
    provideDocumentSymbols() {
      const rootSymbol = new vscode.DocumentSymbol(
        'func', 'detail', vscode.SymbolKind.Function,
        new vscode.Range(0, 0, 1, 0), new vscode.Range(0, 4, 0, 8)
      );
      rootSymbol.children.push(new vscode.DocumentSymbol(
        'nested', '', vscode.SymbolKind.Variable,
        new vscode.Range(1, 0, 1, 5), new vscode.Range(1, 1, 1, 3)
      ));
      return [rootSymbol];
    },
  }));
  context.subscriptions.push(vscode.languages.registerWorkspaceSymbolProvider({
    provideWorkspaceSymbols(query) {
      return [new vscode.SymbolInformation(
        query + 'Sym', vscode.SymbolKind.Class,
        new vscode.Range(0, 0, 0, 1), 'pkg'
      )];
    },
  }));
  context.subscriptions.push(vscode.languages.registerCodeActionsProvider(selector, {
    provideCodeActions(document) {
      const action = new vscode.CodeAction('Ext fix', vscode.CodeActionKind.QuickFix);
      const edit = new vscode.WorkspaceEdit();
      edit.replace(document.uri, new vscode.Range(0, 0, 0, 1), 'F');
      action.edit = edit;
      action.isPreferred = true;
      action.command = new vscode.Command('Run fix', 'ext.runFix', { from: 'action' });
      return [action];
    },
  }));
  context.subscriptions.push(vscode.languages.registerDocumentFormattingEditProvider(selector, {
    provideDocumentFormattingEdits() {
      return [new vscode.TextEdit(new vscode.Range(0, 0, 0, 3), 'fmt')];
    },
  }));
  context.subscriptions.push(vscode.languages.registerRenameProvider(selector, {
    prepareRename(document, position) {
      return {
        range: new vscode.Range(position.line, position.character, position.line, position.character + 3),
        placeholder: 'old',
      };
    },
    provideRenameEdits(document, position, newName) {
      const edit = new vscode.WorkspaceEdit();
      edit.replace(
        document.uri,
        new vscode.Range(position.line, position.character, position.line, position.character + 3),
        newName
      );
      return edit;
    },
  }));
  context.subscriptions.push(vscode.languages.registerHoverProvider({ language: 'ruby' }, {
    provideHover() {
      throw new Error('provider exploded');
    },
  }));
};
"#;
    write_extension(
        &extensions_dir,
        "features",
        &json!({
            "name": "feature-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": ["onLanguage:python"]
        }),
        "extension.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    let file = workspace.join("sample.py");
    let doc_params = |extra: Value| {
        let mut obj = serde_json::Map::new();
        obj.insert("path".into(), json!(file.to_string_lossy()));
        obj.insert("languageId".into(), json!("python"));
        obj.insert("text".into(), json!("def foo():\n    return foo\n"));
        obj.insert("version".into(), json!(3));
        if let Some(extra) = extra.as_object() {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
        Value::Object(obj)
    };
    let wait_provider = |h: &mut HostHarness, id: i64| match h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::ProviderResult { request_id, .. } if *request_id == id)
        })
        .unwrap_or_else(|| panic!("provider result {id} missing; events: {:?}", h.events))
    {
        ExtHostEvent::ProviderResult {
            request_id,
            kind,
            handled,
            result,
        } => {
            assert_eq!(request_id, id);
            (kind, handled, result)
        }
        other => unreachable!("unexpected event: {other:?}"),
    };

    // Calling `provide` triggers `onLanguage:python` activation.
    assert!(h.host.provide(
        "completion",
        doc_params(json!({ "position": { "line": 0, "character": 3 } })),
        40
    ));
    let (kind, handled, result) = wait_provider(&mut h, 40);
    assert_eq!(kind, "completion");
    assert!(handled);
    let value = result.unwrap();
    assert_eq!(value["isIncomplete"], false);
    let items = value["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "items: {items:?}");
    assert_eq!(items[0]["label"], "print");
    assert_eq!(items[0]["kind"], 3); // LSP Function
    assert_eq!(items[1]["label"], "provider:python:3:def");
    assert_eq!(items[1]["insertText"], "provider");
    assert_eq!(items[1]["documentation"], "docs for provider");

    assert!(h.host.provide(
        "hover",
        doc_params(json!({ "position": { "line": 0, "character": 3 } })),
        41
    ));
    let (kind, handled, result) = wait_provider(&mut h, 41);
    assert_eq!(kind, "hover");
    assert!(handled);
    let value = result.unwrap();
    assert_eq!(value["contents"]["value"], "**hover** at 0:3");
    assert_eq!(value["range"]["start"]["character"], 3);

    assert!(h.host.provide(
        "definition",
        doc_params(json!({ "position": { "line": 0, "character": 3 } })),
        42
    ));
    let (_, handled, result) = wait_provider(&mut h, 42);
    assert!(handled);
    let value = result.unwrap();
    let locations = value.as_array().unwrap();
    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0]["uri"],
        format!("file://{}.def", file.to_string_lossy())
    );
    assert_eq!(locations[0]["range"]["start"]["line"], 1);
    assert_eq!(locations[0]["range"]["start"]["character"], 2);

    assert!(h.host.provide(
        "references",
        doc_params(json!({ "position": { "line": 0, "character": 3 } })),
        43
    ));
    let (_, handled, result) = wait_provider(&mut h, 43);
    assert!(handled);
    let value = result.unwrap();
    assert_eq!(value.as_array().unwrap().len(), 2);
    assert_eq!(value[1]["uri"], "file:///tmp/b.py");

    assert!(h.host.provide("documentSymbol", doc_params(json!({})), 44));
    let (_, handled, result) = wait_provider(&mut h, 44);
    assert!(handled);
    let value = result.unwrap();
    let symbols = value.as_array().unwrap();
    assert_eq!(symbols.len(), 1);
    assert_eq!(symbols[0]["name"], "func");
    assert_eq!(symbols[0]["detail"], "detail");
    assert_eq!(symbols[0]["children"][0]["name"], "nested");
    assert_eq!(symbols[0]["children"][0]["selectionRange"]["start"]["character"], 1);

    assert!(h.host.provide(
        "workspaceSymbol",
        doc_params(json!({ "query": "my" })),
        45
    ));
    let (_, handled, result) = wait_provider(&mut h, 45);
    assert!(handled);
    let value = result.unwrap();
    let symbols = value.as_array().unwrap();
    assert_eq!(symbols.len(), 1);
    assert_eq!(symbols[0]["name"], "mySym");
    assert_eq!(symbols[0]["kind"], 5); // LSP Class
    assert_eq!(symbols[0]["containerName"], "pkg");

    assert!(h.host.provide(
        "codeAction",
        doc_params(json!({
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 3 }
            },
            "context": { "diagnostics": [] }
        })),
        46
    ));
    let (_, handled, result) = wait_provider(&mut h, 46);
    assert!(handled);
    let value = result.unwrap();
    let actions = value.as_array().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["title"], "Ext fix");
    assert_eq!(actions[0]["kind"], "quickfix");
    assert_eq!(actions[0]["isPreferred"], true);
    assert_eq!(
        actions[0]["edit"]["changes"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap(),
        &format!("file://{}", file.to_string_lossy())
    );
    assert_eq!(actions[0]["command"]["command"], "ext.runFix");
    assert_eq!(actions[0]["command"]["arguments"][0]["from"], "action");

    assert!(h.host.provide("formatting", doc_params(json!({ "options": {} })), 47));
    let (_, handled, result) = wait_provider(&mut h, 47);
    assert!(handled);
    let value = result.unwrap();
    assert_eq!(value[0]["range"]["end"]["character"], 3);
    assert_eq!(value[0]["newText"], "fmt");

    assert!(h.host.provide(
        "prepareRename",
        doc_params(json!({ "position": { "line": 0, "character": 4 } })),
        48
    ));
    let (kind, handled, result) = wait_provider(&mut h, 48);
    assert_eq!(kind, "prepareRename");
    assert!(handled);
    let value = result.unwrap();
    assert_eq!(value["range"]["start"]["character"], 4);
    assert_eq!(value["range"]["end"]["character"], 7);
    assert_eq!(value["placeholder"], "old");

    assert!(h.host.provide(
        "rename",
        doc_params(json!({
            "position": { "line": 0, "character": 4 },
            "newName": "renamed"
        })),
        49
    ));
    let (_, handled, result) = wait_provider(&mut h, 49);
    assert!(handled);
    let value = result.unwrap();
    let changes = value["changes"].as_object().unwrap();
    let edits = changes
        .get(&format!("file://{}", file.to_string_lossy()))
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["newText"], "renamed");
    assert_eq!(edits[0]["range"]["start"]["character"], 4);

    // No matching provider: unhandled so the caller can show its default
    // "no language server" message.
    assert!(h.host.provide(
        "hover",
        doc_params(json!({ "languageId": "plaintext", "position": { "line": 0, "character": 0 } })),
        50
    ));
    let (kind, handled, result) = wait_provider(&mut h, 50);
    assert_eq!(kind, "hover");
    assert!(!handled);
    assert!(result.unwrap().is_null());

    // Provider exceptions become handled errors.
    assert!(h.host.provide(
        "hover",
        doc_params(json!({ "path": "/tmp/a.rb", "languageId": "ruby", "position": { "line": 0, "character": 0 } })),
        51
    ));
    let (_, handled, result) = wait_provider(&mut h, 51);
    assert!(handled);
    assert_eq!(result.unwrap_err(), "provider exploded");

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn quick_pick_and_input_box_round_trip() {
    let root = temp_root("prompts");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');

exports.activate = function (context) {
  context.subscriptions.push(vscode.commands.registerCommand('prompt.demo', async () => {
    const single = await vscode.window.showQuickPick([
      { label: 'Alpha', description: 'first', detail: 'a1', picked: true },
      'Beta',
    ], { title: 'Pick one', placeHolder: 'Choose an item' });
    const many = await vscode.window.showQuickPick(['One', 'Two', 'Three'], { canPickMany: true });
    const text = await vscode.window.showInputBox({
      title: 'Name',
      prompt: 'Enter your name',
      placeHolder: 'type here',
      value: 'seed',
    });
    const cancelled = await vscode.window.showInputBox({ title: 'Cancel me' });
    console.log('PROMPT:' + JSON.stringify({
      single: single && typeof single === 'object' ? single.label : single,
      many,
      text,
      cancelled: cancelled === undefined,
    }));
  }));
};
"#;
    write_extension(
        &extensions_dir,
        "prompts",
        &json!({
            "name": "prompt-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": ["onCommand:prompt.demo"],
            "contributes": {
                "commands": [{ "command": "prompt.demo", "title": "Prompt Demo" }]
            }
        }),
        "extension.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    assert!(h.host.execute_command("prompt.demo", 1));

    let pick = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ShowQuickPick { .. }))
        .expect("quick pick event");
    let request_id = match pick {
        ExtHostEvent::ShowQuickPick {
            request_id,
            items,
            title,
            placeholder,
            can_pick_many,
        } => {
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].label, "Alpha");
            assert_eq!(items[0].description.as_deref(), Some("first"));
            assert_eq!(items[0].detail.as_deref(), Some("a1"));
            assert!(items[0].picked);
            assert_eq!(items[1].label, "Beta");
            assert_eq!(title.as_deref(), Some("Pick one"));
            assert_eq!(placeholder.as_deref(), Some("Choose an item"));
            assert!(!can_pick_many);
            request_id
        }
        other => unreachable!("unexpected event: {other:?}"),
    };
    assert!(h.host.respond_prompt(request_id, json!(1)));

    let many = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ShowQuickPick { .. }))
        .expect("multi quick pick event");
    let request_id = match many {
        ExtHostEvent::ShowQuickPick {
            request_id,
            items,
            can_pick_many,
            ..
        } => {
            assert!(can_pick_many);
            assert_eq!(
                items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
                vec!["One", "Two", "Three"]
            );
            request_id
        }
        other => unreachable!("unexpected event: {other:?}"),
    };
    assert!(h.host.respond_prompt(request_id, json!([0, 2])));

    let input = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ShowInputBox { .. }))
        .expect("input box event");
    let request_id = match input {
        ExtHostEvent::ShowInputBox {
            request_id,
            title,
            prompt,
            placeholder,
            value,
            password,
        } => {
            assert_eq!(title.as_deref(), Some("Name"));
            assert_eq!(prompt.as_deref(), Some("Enter your name"));
            assert_eq!(placeholder.as_deref(), Some("type here"));
            assert_eq!(value, "seed");
            assert!(!password);
            request_id
        }
        other => unreachable!("unexpected event: {other:?}"),
    };
    assert!(h.host.respond_prompt(request_id, json!("Ada")));

    let cancel = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ShowInputBox { .. }))
        .expect("cancel input box event");
    let request_id = match cancel {
        ExtHostEvent::ShowInputBox { request_id, .. } => request_id,
        other => unreachable!("unexpected event: {other:?}"),
    };
    assert!(h.host.respond_prompt(request_id, Value::Null));

    let output = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Output { text, .. } if text.contains("PROMPT:"))
        })
        .expect("prompt output event");
    let text = match output {
        ExtHostEvent::Output { text, .. } => text,
        other => unreachable!("unexpected event: {other:?}"),
    };
    let json_start = text.find("PROMPT:").unwrap() + "PROMPT:".len();
    let parsed: Value = serde_json::from_str(text[json_start..].trim()).unwrap();
    assert_eq!(parsed["single"], "Beta");
    assert_eq!(parsed["many"], json!(["One", "Three"]));
    assert_eq!(parsed["text"], "Ada");
    assert_eq!(parsed["cancelled"], true);

    let result = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::CommandResult { .. }))
        .expect("command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected event: {other:?}"),
    }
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
