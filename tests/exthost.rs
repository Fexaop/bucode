// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// End-to-end tests for the Bun extension host: real Bun process, embedded
// host/shim extraction, JSON-lines protocol and fixture extensions written to
// temporary directories.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use bucode::services::exthost::{
    ActiveEditorSnapshot, CommandContribution, ExtChatEditorContext, ExtChatPart,
    ExtDebugBreakpoint, ExtDebugSession, ExtEdit, ExtFileOperation, ExtHostEvent,
    ExtHostMessage, ExtPosition, ExtRange, ExtSelection, ExtTextChange, ExtWorkspaceTextEdit,
    ExtensionHost, ExtensionHostOptions, ExtensionInfo, ViewRemoteName,
};
use serde_json::{Value, json};

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

thread_local! {
    static TEMP_DIR_GUARDS: RefCell<Vec<TempDirGuard>> = RefCell::new(Vec::new());
}

fn register_temp_dir(path: &Path) {
    TEMP_DIR_GUARDS.with(|guards| guards.borrow_mut().push(TempDirGuard(path.to_path_buf())));
}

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
    register_temp_dir(&dir);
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

fn drain_context_keys(h: &mut HostHarness) -> Vec<(String, Value)> {
    let mut keys = Vec::new();
    let mut remaining = Vec::new();
    for event in h.events.drain(..) {
        match event {
            ExtHostEvent::ContextKey { key, value } => keys.push((key, value)),
            other => remaining.push(other),
        }
    }
    h.events = remaining;
    keys
}

fn command_exists(commands: &[CommandContribution], id: &str) -> Option<CommandContribution> {
    commands.iter().find(|c| c.command == id).cloned()
}

fn execute_command_result(
    h: &mut HostHarness,
    command: &str,
    request_id: i64,
    timeout: Duration,
) -> (bool, Option<String>, Option<Value>) {
    assert!(h.host.execute_command(command, request_id));
    let event = h
        .wait_for(timeout, |e| {
            matches!(
                e,
                ExtHostEvent::CommandResult { request_id: id, .. } if *id == request_id
            )
        })
        .unwrap_or_else(|| {
            panic!("timed out waiting for command result for '{command}' (#{request_id})")
        });
    match event {
        ExtHostEvent::CommandResult { ok, error, result, .. } => (ok, error, result),
        other => unreachable!("unexpected event: {other:?}"),
    }
}

fn wait_language_response(
    h: &mut HostHarness,
    id: i64,
    timeout: Duration,
) -> (String, bool, bool, Value, Option<String>) {
    let event = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::LanguageResponse { request_id, .. } if *request_id == id)
        })
        .unwrap_or_else(|| panic!("timed out waiting for language response {id}"));
    match event {
        ExtHostEvent::LanguageResponse {
            kind,
            matched,
            ok,
            result,
            error,
            ..
        } => (kind, matched, ok, result, error),
        other => unreachable!("unexpected event: {other:?}"),
    }
}

fn wait_info_message(h: &mut HostHarness, timeout: Duration, prefix: &str) -> String {
    let event = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { level, text } if level == "info" && text.starts_with(prefix))
        })
        .unwrap_or_else(|| panic!("timed out waiting for message '{prefix}'; events: {:?}", h.events));
    match event {
        ExtHostEvent::Message { text, .. } => text,
        other => unreachable!("unexpected: {other:?}"),
    }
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
                ..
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
            ..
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
fn failed_extensions_remove_partial_commands_and_report_accurate_errors() {
    let root = temp_root("failed-commands");
    let extensions_dir = root.join("extensions");
    fs::create_dir_all(&extensions_dir).unwrap();

    write_extension(
        &extensions_dir,
        "a-eager-fail",
        &json!({
            "name": "eager-fail",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [
                    { "command": "eager.partial", "title": "Eager Partial" },
                    { "command": "shared.cmd", "title": "Shared" }
                ]
            }
        }),
        "index.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('eager.partial', () => 'stale-partial');
  vscode.commands.registerCommand('eager.secret', () => 'stale-secret');
  vscode.commands.registerCommand('shared.cmd', () => 'stale-shared');
  throw new Error('eager activation exploded');
};
"#,
    );
    write_extension(
        &extensions_dir,
        "b-healthy",
        &json!({
            "name": "healthy",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [
                    { "command": "shared.cmd", "title": "Shared" },
                    { "command": "healthy.cmd", "title": "Healthy" }
                ]
            }
        }),
        "index.js",
        r#"
const vscode = require('vscode');
vscode.commands.registerCommand('shared.cmd', () => 'healthy-shared');
exports.activate = function () {
  vscode.commands.registerCommand('healthy.cmd', () => 'healthy-ok');
};
"#,
    );
    write_extension(
        &extensions_dir,
        "c-lazy-fail",
        &json!({
            "name": "lazy-fail",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "contributes": {
                "commands": [{ "command": "lazy.cmd", "title": "Lazy" }]
            }
        }),
        "index.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('lazy.partial', () => 'stale');
  throw new Error('lazy activation exploded');
};
"#,
    );
    write_extension(
        &extensions_dir,
        "d-lenient",
        &json!({
            "name": "lenient",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "contributes": {
                "commands": [{ "command": "lenient.missing", "title": "Missing" }]
            }
        }),
        "index.js",
        "exports.activate = function () {};\n",
    );
    write_extension(
        &extensions_dir,
        "e-disabled",
        &json!({
            "name": "disabled",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [{ "command": "disabled.cmd", "title": "Disabled" }]
            }
        }),
        "index.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('disabled.cmd', () => 'should-not-run');
};
"#,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        disabled_extensions: vec!["acme.disabled".to_string()],
        ..Default::default()
    });
    let timeout = Duration::from_secs(15);
    let (extensions, commands) = h.wait_ready(timeout);
    assert_eq!(extensions.len(), 5, "extensions: {extensions:?}");
    let eager = extensions
        .iter()
        .find(|ext| ext.id == "acme.eager-fail")
        .expect("eager extension");
    assert!(!eager.failed, "Ready is emitted before eager activation runs");
    let disabled = extensions
        .iter()
        .find(|ext| ext.id == "acme.disabled")
        .expect("disabled extension");
    assert!(!disabled.enabled);
    assert!(command_exists(&commands, "eager.partial").is_some());
    assert!(command_exists(&commands, "shared.cmd").is_some());
    assert!(
        command_exists(&commands, "disabled.cmd").is_none(),
        "disabled extension command must not be contributed: {commands:?}"
    );

    let failed_event = h
        .wait_for(timeout, |e| {
            matches!(
                e,
                ExtHostEvent::ExtensionFailed { id, .. } if id == "acme.eager-fail"
            )
        })
        .expect("eager activation failure should emit extensionFailed");
    match failed_event {
        ExtHostEvent::ExtensionFailed { id, error } => {
            assert_eq!(id, "acme.eager-fail");
            assert_eq!(error, "eager activation exploded");
        }
        other => unreachable!("unexpected event: {other:?}"),
    }
    h.wait_for(timeout, |e| {
        matches!(
            e,
            ExtHostEvent::Log { message } if message == "[acme.healthy] activated"
        )
    })
    .expect("healthy eager extension should finish activating");

    // Partial registrations made before the failure are no longer live.
    for (request_id, command) in [
        (11, "eager.partial"),
        (12, "eager.secret"),
    ] {
        let (ok, error, _) = execute_command_result(&mut h, command, request_id, timeout);
        assert!(!ok, "{command} should not run after its extension failed");
        let error = error.unwrap_or_default();
        assert!(
            error.contains(&format!("command '{command}'"))
                && error.contains("acme.eager-fail")
                && error.contains("failed to activate")
                && error.contains("eager activation exploded"),
            "unexpected error for {command}: {error}"
        );
    }

    // A healthy extension's registration survives failure cleanup even when
    // the failed extension registered the same command later.
    let (ok, error, result) = execute_command_result(&mut h, "shared.cmd", 13, timeout);
    assert!(ok, "shared.cmd failed: {error:?}");
    assert_eq!(result, Some(json!("healthy-shared")));
    let (ok, error, result) = execute_command_result(&mut h, "healthy.cmd", 14, timeout);
    assert!(ok, "healthy.cmd failed: {error:?}");
    assert_eq!(result, Some(json!("healthy-ok")));

    // Lazy activation failures are reported for the requested command and
    // clean up registrations made before the throw.
    let (ok, error, _) = execute_command_result(&mut h, "lazy.cmd", 15, timeout);
    assert!(!ok);
    let error = error.unwrap_or_default();
    assert!(
        error.contains("command 'lazy.cmd'")
            && error.contains("acme.lazy-fail")
            && error.contains("failed to activate")
            && error.contains("lazy activation exploded"),
        "unexpected lazy error: {error}"
    );
    h.wait_for(timeout, |e| {
        matches!(
            e,
            ExtHostEvent::ExtensionFailed { id, .. } if id == "acme.lazy-fail"
        )
    })
    .expect("lazy activation failure should emit extensionFailed");
    let (ok, error, _) = execute_command_result(&mut h, "lazy.partial", 16, timeout);
    assert!(!ok);
    let error = error.unwrap_or_default();
    assert!(
        error.contains("acme.lazy-fail")
            && error.contains("failed to activate")
            && error.contains("lazy activation exploded"),
        "unexpected error for lazy.partial: {error}"
    );

    let (ok, error, _) = execute_command_result(&mut h, "lenient.missing", 17, timeout);
    assert!(!ok);
    let error = error.unwrap_or_default();
    assert!(
        error.contains("command 'lenient.missing'")
            && error.contains("acme.lenient")
            && error.contains("not registered"),
        "unexpected lenient error: {error}"
    );

    let (ok, error, _) = execute_command_result(&mut h, "disabled.cmd", 18, timeout);
    assert!(!ok);
    let error = error.unwrap_or_default();
    assert!(
        error.contains("command 'disabled.cmd'")
            && error.contains("acme.disabled")
            && error.contains("disabled")
            && !error.contains("failed to activate"),
        "unexpected disabled error: {error}"
    );

    let (ok, error, _) = execute_command_result(&mut h, "totally.unknown", 19, timeout);
    assert!(!ok);
    let error = error.unwrap_or_default();
    assert!(
        error.contains("command 'totally.unknown'") && error.contains("not found"),
        "unexpected unknown command error: {error}"
    );

    let activated_disabled = h.wait_for(Duration::from_millis(250), |e| {
        matches!(
            e,
            ExtHostEvent::Log { message } if message.contains("acme.disabled") && message.contains("activated")
        )
    });
    assert!(activated_disabled.is_none(), "disabled extension must not activate");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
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

#[cfg(unix)]
#[test]
fn host_spawn_disables_bun_runtime_auto_install() {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_root("no-install");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let args_log = root.join("bun-args.txt");
    let wrapper = root.join("bun-wrapper");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > \"$BUN_ARGS_LOG\"\n\
             found=0\n\
             for arg in \"$@\"; do\n\
               if [ \"$arg\" = \"--no-install\" ]; then found=1; fi\n\
             done\n\
             if [ \"$found\" != \"1\" ]; then\n\
               echo 'runtime auto-install flag missing' >&2\n\
               exit 97\n\
             fi\n\
             exec bun \"$@\"\n"
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&wrapper).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&wrapper, perms).unwrap();

    write_extension(
        &extensions_dir,
        "missing-dep",
        &json!({
            "name": "missing-dep",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["*"]
        }),
        "extension.js",
        "require('bucode-missing-package-for-no-install-test');\nexports.activate = function () { return {}; };\n",
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        bun: Some(wrapper.to_string_lossy().into_owned()),
        env: [(
            "BUN_ARGS_LOG".to_string(),
            args_log.to_string_lossy().into_owned(),
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, _commands) = h.wait_ready(timeout);
    assert_eq!(extensions.len(), 1, "extensions: {extensions:?}");

    let log = h
        .wait_for(timeout, |e| match e {
            ExtHostEvent::Log { message } => {
                message.contains("acme.missing-dep") && message.contains("activation failed")
            }
            _ => false,
        })
        .expect("missing module should fail activation");
    match log {
        ExtHostEvent::Log { message } => {
            assert!(
                message.contains("Cannot find module") || message.contains("Cannot find package"),
                "unexpected activation error: {message}"
            );
        }
        _ => unreachable!(),
    }

    let args = fs::read_to_string(&args_log).expect("wrapper should record bun argv");
    let args: Vec<&str> = args.lines().collect();
    assert!(
        args.iter().any(|arg| *arg == "--no-install"),
        "host must spawn bun with --no-install; argv: {args:?}"
    );
    assert!(
        args.iter().any(|arg| arg.ends_with("app/out/bootstrap-fork.js")),
        "the staged bootstrap entrypoint must be passed after --no-install; argv: {args:?}"
    );

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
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
  const closedSub = vscode.workspace.onDidCloseTextDocument(function (doc) {
    vscode.window.showInformationMessage(
      'closed:' + doc.uri.fsPath + ':' + vscode.workspace.textDocuments.length
    );
  });
  void openedSub;
  void changedSub;
  void closedSub;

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

    assert!(h.host.did_change_incremental(
        &doc_path,
        vec![ExtTextChange {
            start: ExtPosition { line: 0, character: 1 },
            end: ExtPosition { line: 1, character: 1 },
            text: "!\nX".into(),
        }],
        3,
    ));
    let changed_inc = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("changed:a!"))
        })
        .expect("incremental did_change should fire onDidChangeTextDocument");
    match changed_inc {
        ExtHostEvent::Message { text, .. } => {
            assert_eq!(text, "changed:a!\nX\n:3:rust:3");
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    // Closing removes the document from workspace.textDocuments and fires
    // onDidCloseTextDocument with the final snapshot.
    assert!(h.host.did_close(&doc_path));
    let closed = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("closed:"))
        })
        .expect("did_close should fire onDidCloseTextDocument");
    match closed {
        ExtHostEvent::Message { text, .. } => {
            assert_eq!(text, format!("closed:{}:0", doc_path.display()));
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
fn default_extensions_dirs_exclude_workspace_local_dirs() {
    let workspace = PathBuf::from("/tmp/bucode-ws-example");
    let dirs = ExtensionHost::default_extensions_dirs(Some(&workspace));
    assert!(
        dirs.iter().all(|d| !d.starts_with(&workspace)),
        "workspace-local dirs must require explicit trust: {dirs:?}"
    );
    assert!(
        dirs.iter()
            .any(|d| d.ends_with(Path::new("extensions")) && !d.starts_with(&workspace)),
        "dirs: {dirs:?}"
    );
    assert_eq!(ExtensionHost::default_extensions_dirs(None).len(), 1);
}

#[test]
fn ui_messages_quick_pick_and_input_box_round_trip() {
    let root = temp_root("ui");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  vscode.commands.registerCommand('sample.ui', async function () {
    const action = await vscode.window.showInformationMessage('pick action', 'One', { title: 'Two' });
    vscode.window.showInformationMessage('action:' + (typeof action === 'string' ? action : action && action.title));
    const picked = await vscode.window.showQuickPick(['alpha', { label: 'beta', description: 'second' }], { placeHolder: 'pick one', title: 'Pick' });
    vscode.window.showInformationMessage('picked:' + (typeof picked === 'string' ? picked : picked && picked.label));
    const typed = await vscode.window.showInputBox({ prompt: 'name?', placeHolder: 'type it', value: 'pre' });
    vscode.window.showInformationMessage('typed:' + typed);
    return true;
  });
};
"#;
    write_extension(
        &extensions_dir,
        "ui",
        &json!({
            "name": "ui-ext",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["onCommand:sample.ui"],
            "contributes": { "commands": [{ "command": "sample.ui", "title": "UI" }] }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    assert!(h.host.execute_command("sample.ui", 91));
    let mut messages = Vec::new();
    let mut saw_action = false;
    let mut saw_pick = false;
    let mut saw_input = false;
    let mut command_ok = None;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && command_ok.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = match h.rx.recv_timeout(remaining) {
            Ok(event) => event,
            Err(_) => break,
        };
        match event {
            ExtHostEvent::UiRequest {
                request_id,
                kind,
                message,
                items,
                ..
            } if kind == "message" => {
                saw_action = true;
                assert_eq!(message, "pick action");
                let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
                assert_eq!(labels, vec!["One", "Two"]);
                h.host.respond_ui(request_id, json!(1));
            }
            ExtHostEvent::UiRequest {
                request_id,
                kind,
                title,
                placeholder,
                can_pick_many,
                items,
                ..
            } if kind == "quickPick" => {
                saw_pick = true;
                assert_eq!(title, "Pick");
                assert_eq!(placeholder, "pick one");
                assert!(!can_pick_many);
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].label, "alpha");
                assert_eq!(items[1].label, "beta");
                assert_eq!(items[1].description, "second");
                h.host.respond_ui(request_id, json!(1));
            }
            ExtHostEvent::UiRequest {
                request_id,
                kind,
                prompt,
                placeholder,
                value,
                password,
                ..
            } if kind == "inputBox" => {
                saw_input = true;
                assert_eq!(prompt, "name?");
                assert_eq!(placeholder, "type it");
                assert_eq!(value, "pre");
                assert!(!password);
                h.host
                    .respond_ui(request_id, Value::String("typed value".into()));
            }
            ExtHostEvent::Message { text, .. } => messages.push(text),
            ExtHostEvent::CommandResult {
                request_id,
                ok,
                error,
                ..
            } => {
                assert_eq!(request_id, 91);
                assert!(ok, "ui command failed: {error:?}");
                command_ok = Some(ok);
            }
            other => h.events.push(other),
        }
    }
    assert!(saw_action && saw_pick && saw_input);
    assert_eq!(command_ok, Some(true));
    assert!(messages.iter().any(|m| m == "action:Two"), "{messages:?}");
    assert!(messages.iter().any(|m| m == "picked:beta"), "{messages:?}");
    assert!(
        messages.iter().any(|m| m == "typed:typed value"),
        "{messages:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn terminal_api_creates_sends_text_shows_and_disposes() {
    let root = temp_root("term-api");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  vscode.commands.registerCommand('sample.term', function () {
    const terminal = vscode.window.createTerminal({
      name: 'Ext Term',
      shellPath: '/bin/sh',
      shellArgs: ['-l'],
      cwd: '/tmp',
      env: { FOO: 'bar' },
    });
    vscode.window.showInformationMessage('term:' + vscode.window.terminals.length + ':' + (vscode.window.terminals[0] === terminal));
    terminal.show(true);
    terminal.sendText('hello', true);
    terminal.sendText('prompt', false);
    const closed = [];
    terminal.onDidClose(() => closed.push('closed'));
    terminal.dispose();
    vscode.window.showInformationMessage('after:' + vscode.window.terminals.length + ':' + String(vscode.window.activeTerminal) + ':' + closed.join(','));
    return true;
  });
};
"#;
    write_extension(
        &extensions_dir,
        "term",
        &json!({
            "name": "term-ext",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["onCommand:sample.term"],
            "contributes": { "commands": [{ "command": "sample.term", "title": "Terminal" }] }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    assert!(h.host.execute_command("sample.term", 71));
    let mut messages = Vec::new();
    let mut terminal_id: Option<i64> = None;
    let mut saw_create = false;
    let mut saw_show = false;
    let mut saw_text = false;
    let mut saw_dispose = false;
    let mut command_ok = None;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && command_ok.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = match h.rx.recv_timeout(remaining) {
            Ok(event) => event,
            Err(_) => break,
        };
        match event {
            ExtHostEvent::TerminalCreate {
                id,
                name,
                shell_path,
                shell_args,
                cwd,
                env,
                pty: _,
            } => {
                saw_create = true;
                assert_eq!(name, "Ext Term");
                assert_eq!(shell_path.as_deref(), Some("/bin/sh"));
                assert_eq!(shell_args, vec!["-l"]);
                assert_eq!(cwd.as_deref(), Some(std::path::Path::new("/tmp")));
                assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
                terminal_id = Some(id);
            }
            ExtHostEvent::TerminalShow {
                id,
                preserve_focus,
            } => {
                saw_show = true;
                assert_eq!(Some(id), terminal_id);
                assert!(preserve_focus);
            }
            ExtHostEvent::TerminalSendText {
                id,
                text,
                add_newline,
            } => {
                saw_text = true;
                assert_eq!(Some(id), terminal_id);
                if text == "hello" {
                    assert!(add_newline);
                } else {
                    assert_eq!(text, "prompt");
                    assert!(!add_newline);
                }
            }
            ExtHostEvent::TerminalDispose { id } => {
                saw_dispose = true;
                assert_eq!(Some(id), terminal_id);
            }
            ExtHostEvent::Message { text, .. } => messages.push(text),
            ExtHostEvent::CommandResult {
                request_id,
                ok,
                error,
                ..
            } => {
                assert_eq!(request_id, 71);
                assert!(ok, "terminal command failed: {error:?}");
                command_ok = Some(ok);
            }
            other => h.events.push(other),
        }
    }
    assert!(saw_create && saw_show && saw_text && saw_dispose);
    assert_eq!(command_ok, Some(true));
    assert!(messages.iter().any(|m| m == "term:1:true"), "{messages:?}");
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("after:0:undefined:closed")),
        "{messages:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn send_serializes_messages_for_protocol() {
    // The enum serialization is part of the stdin protocol contract: every
    // variant is internally tagged with camelCase `type`, renamed fields keep
    // the host's expected spelling, and omitted optionals stay absent.
    let value = serde_json::to_value(ExtHostMessage::AckEdit { id: 3, ok: true }).unwrap();
    assert_eq!(value, json!({ "type": "ackEdit", "id": 3, "ok": true }));
    let value = serde_json::to_value(ExtHostMessage::AckSettingUpdate {
        id: 4,
        ok: false,
        error: Some("denied".into()),
    })
    .unwrap();
    assert_eq!(
        value,
        json!({ "type": "ackSettingUpdate", "id": 4, "ok": false, "error": "denied" })
    );
    let value = serde_json::to_value(ExtHostMessage::AckSettingUpdate {
        id: 5,
        ok: true,
        error: None,
    })
    .unwrap();
    assert_eq!(value, json!({ "type": "ackSettingUpdate", "id": 5, "ok": true }));

    let value = serde_json::to_value(ExtHostMessage::ExecuteCommand {
        id: 6,
        command: "sample.hello".into(),
        args: vec![json!("one"), json!({ "n": 2 })],
    })
    .unwrap();
    assert_eq!(
        value,
        json!({
            "type": "executeCommand",
            "id": 6,
            "command": "sample.hello",
            "args": ["one", { "n": 2 }]
        })
    );
    let value = serde_json::to_value(ExtHostMessage::DidOpen {
        path: PathBuf::from("/tmp/a.py"),
        language_id: "python".into(),
        text: "x\r\ny".into(),
        version: 0,
    })
    .unwrap();
    assert_eq!(
        value,
        json!({
            "type": "didOpen",
            "path": "/tmp/a.py",
            "languageId": "python",
            "text": "x\r\ny",
            "version": 0
        })
    );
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
    let value = serde_json::to_value(ExtHostMessage::DidSave {
        path: PathBuf::from("/tmp/a"),
    })
    .unwrap();
    assert_eq!(value, json!({ "type": "didSave", "path": "/tmp/a" }));
    let value = serde_json::to_value(ExtHostMessage::DidClose {
        path: PathBuf::from("/tmp/a"),
    })
    .unwrap();
    assert_eq!(value, json!({ "type": "didClose", "path": "/tmp/a" }));
    let value = serde_json::to_value(ExtHostMessage::FileSystemEvent {
        kind: "change".into(),
        path: PathBuf::from("/tmp/a"),
    })
    .unwrap();
    assert_eq!(
        value,
        json!({ "type": "fileSystemEvent", "kind": "change", "path": "/tmp/a" })
    );
    let value = serde_json::to_value(ExtHostMessage::Ack {
        id: 7,
        ok: true,
        error: None,
        value: Some(json!({ "ready": true })),
    })
    .unwrap();
    assert_eq!(
        value,
        json!({ "type": "ack", "id": 7, "ok": true, "value": { "ready": true } })
    );
    let value = serde_json::to_value(ExtHostMessage::Shutdown).unwrap();
    assert_eq!(value, json!({ "type": "shutdown" }));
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
    await vscode.commands.executeCommand('vscode.openWith', vscode.Uri.file(diskPath), 'acme.customEditor');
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

    // `vscode.openWith` awaited before the configuration updates.
    let opened = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ShowDocument { .. }))
        .expect("vscode.openWith should emit ShowDocument instead of failing");
    match opened {
        ExtHostEvent::ShowDocument {
            request_id,
            path,
            selection,
            preserve_focus,
            preview,
            view_type,
        } => {
            assert_eq!(path, workspace.join("disk.txt"));
            assert_eq!(selection, None);
            assert!(!preserve_focus);
            assert!(!preview);
            assert_eq!(view_type.as_deref(), Some("default"));
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let custom_open = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ShowDocument { .. }))
        .expect("vscode.openWith custom viewType should emit ShowDocument");
    match custom_open {
        ExtHostEvent::ShowDocument {
            request_id,
            path,
            view_type,
            ..
        } => {
            assert_eq!(path, workspace.join("disk.txt"));
            assert_eq!(view_type.as_deref(), Some("acme.customEditor"));
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    // The shim resolves an omitted ConfigurationTarget to Workspace (2), and
    // both update() promises wait for ackSettingUpdate before the next one is
    // issued.
    let update = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::SettingUpdate { .. }))
        .expect("configuration.update should notify the workbench");
    match update {
        ExtHostEvent::SettingUpdate {
            request_id,
            key,
            value,
            target,
        } => {
            assert!(request_id > 0);
            assert_eq!(key, "sample.value");
            assert_eq!(value, json!("updated"));
            assert_eq!(target, Some(2));
            assert!(h.host.ack_setting_update(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let ws_update = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::SettingUpdate { .. })
        })
        .expect("workspace configuration.update should notify the workbench");
    match ws_update {
        ExtHostEvent::SettingUpdate {
            request_id,
            key,
            value,
            target,
        } => {
            assert!(request_id > 0);
            assert_eq!(key, "sample.workspaceSetting");
            assert_eq!(value, json!("ws"));
            assert_eq!(target, Some(2));
            assert!(h.host.ack_setting_update(request_id, true, None));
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
fn diagnostics_collection_aggregation_and_queries_match_vscode() {
    let root = temp_root("diagnostics-api");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');
const path = require('path');

exports.activate = function (context) {
  context.subscriptions.push(vscode.commands.registerCommand('diag.run', function () {
    const assert = (cond, msg) => { if (!cond) throw new Error('assert: ' + msg); };
    const root = vscode.workspace.rootPath;
    const A = vscode.Uri.file(path.join(root, 'a.py'));
    const B = vscode.Uri.file(path.join(root, 'b.py'));
    const C = vscode.Uri.file(path.join(root, 'c.py'));
    const T = vscode.Uri.file(path.join(root, 'target.py'));
    const changes = [];
    const sub = vscode.languages.onDidChangeDiagnostics((e) => {
      changes.push(e.uris.map((u) => path.basename(u.fsPath)).sort().join(','));
    });
    const names = () => vscode.languages.getDiagnostics()
      .map(([uri, list]) => path.basename(uri.fsPath) + ':' + list.map((d) => d.message).join('|'))
      .sort()
      .join(';');

    assert(vscode.languages.getDiagnostics().length === 0, 'initial global empty');
    assert(vscode.languages.getDiagnostics(A).length === 0, 'initial resource empty');
    const c1 = vscode.languages.createDiagnosticCollection('one');
    const c2 = vscode.languages.createDiagnosticCollection('two');

    const d1 = new vscode.Diagnostic(
      new vscode.Range(0, 0, 0, 3),
      'first',
      vscode.DiagnosticSeverity.Warning
    );
    d1.source = 'pylance';
    d1.code = { value: 'P1', target: T };
    d1.tags = [vscode.DiagnosticTag.Unnecessary];
    d1.relatedInformation = [
      new vscode.DiagnosticRelatedInformation(
        new vscode.Location(B, new vscode.Range(1, 0, 1, 2)),
        'related'
      )
    ];

    c1.set(A, [d1]);
    assert(changes[changes.length - 1] === 'a.py', 'first set event');
    const check = vscode.languages.getDiagnostics(A);
    assert(check.length === 1, 'resource len 1');
    assert(check[0] instanceof vscode.Diagnostic, 'Diagnostic instance');
    assert(check[0].range instanceof vscode.Range, 'Range instance');
    assert(check[0].severity === vscode.DiagnosticSeverity.Warning, 'severity');
    assert(check[0].message === 'first', 'message');
    assert(check[0].source === 'pylance', 'source');
    assert(check[0].code && check[0].code.value === 'P1', 'code value');
    assert(check[0].code.target instanceof vscode.Uri, 'code target instance');
    assert(check[0].code.target.toString() === T.toString(), 'code target');
    assert(
      Array.isArray(check[0].tags) && check[0].tags[0] === vscode.DiagnosticTag.Unnecessary,
      'tags'
    );
    assert(check[0].relatedInformation.length === 1, 'related len');
    const rel = check[0].relatedInformation[0];
    assert(rel instanceof vscode.DiagnosticRelatedInformation, 'related instance');
    assert(rel.message === 'related', 'related message');
    assert(rel.location instanceof vscode.Location, 'location instance');
    assert(rel.location.uri.toString() === B.toString(), 'related uri');
    assert(rel.location.range instanceof vscode.Range, 'related range');
    const globalOne = vscode.languages.getDiagnostics();
    assert(globalOne.length === 1, 'global len 1');
    assert(globalOne[0][0] instanceof vscode.Uri, 'global uri instance');
    assert(globalOne[0][0].toString() === A.toString(), 'global uri');
    assert(globalOne[0][1].length === 1, 'global diag len');

    let count = changes.length;
    c1.set(A, []);
    assert(changes.length === count + 1 && changes[changes.length - 1] === 'a.py', 'empty set event');
    assert(vscode.languages.getDiagnostics(A).length === 0, 'empty set clear');
    assert(vscode.languages.getDiagnostics().length === 0, 'empty set global');
    count = changes.length;
    c1.set(A, []);
    assert(changes.length === count, 'redundant empty set silent');
    c1.delete(A);
    assert(changes.length === count, 'delete empty silent');
    c1.delete(A);
    assert(changes.length === count, 'delete absent silent');

    c1.set(A, [d1]);
    const d2 = new vscode.Diagnostic(
      new vscode.Range(2, 0, 2, 4),
      'second',
      vscode.DiagnosticSeverity.Error
    );
    d2.source = 'ruff';
    c2.set(A, [d2]);
    const both = vscode.languages.getDiagnostics(A);
    assert(both.length === 2, 'duplicates across collections');
    assert(both[0].message === 'first' && both[1].message === 'second', 'collection order');
    assert(vscode.languages.getDiagnostics().length === 1, 'single global uri');
    assert(vscode.languages.getDiagnostics()[0][1].length === 2, 'global duplicates');

    count = changes.length;
    c1.set(B, []);
    assert(changes.length === count, 'empty set on fresh uri silent');
    assert(names() === 'a.py:first|second', 'empty entry filtered from global: ' + names());

    const d3 = new vscode.Diagnostic(
      new vscode.Range(0, 0, 0, 1),
      'discarded',
      vscode.DiagnosticSeverity.Information
    );
    const d4 = new vscode.Diagnostic(
      new vscode.Range(0, 0, 0, 1),
      'discarded2',
      vscode.DiagnosticSeverity.Information
    );
    const d5 = new vscode.Diagnostic(
      new vscode.Range(0, 0, 0, 2),
      'batch',
      vscode.DiagnosticSeverity.Hint
    );
    const d6 = new vscode.Diagnostic(
      new vscode.Range(0, 0, 0, 2),
      'third',
      vscode.DiagnosticSeverity.Information
    );
    c1.set([
      [B, [d3]],
      [B, [d4]],
      [B, undefined],
      [B, [d5]],
      [C, [d6]],
    ]);
    assert(
      changes[changes.length - 1] === 'b.py,c.py',
      'entries batched event: ' + changes.join('/')
    );
    assert(
      vscode.languages.getDiagnostics(B).length === 1 &&
        vscode.languages.getDiagnostics(B)[0].message === 'batch',
      'entries duplicate concat/reset'
    );
    assert(
      vscode.languages.getDiagnostics(C).length === 1 &&
        vscode.languages.getDiagnostics(C)[0].message === 'third',
      'entries c'
    );
    assert(names() === 'a.py:first|second;b.py:batch;c.py:third', 'names after entries: ' + names());

    c1.set(B, [d6]);
    assert(vscode.languages.getDiagnostics(B)[0].message === 'third', 'single replacement');
    assert(changes[changes.length - 1] === 'b.py', 'replacement event');

    c1.delete(C);
    assert(changes[changes.length - 1] === 'c.py', 'delete event');
    assert(vscode.languages.getDiagnostics(C).length === 0, 'delete gone');

    c1.delete(A);
    assert(changes[changes.length - 1] === 'a.py', 'delete one collection event');
    const remaining = vscode.languages.getDiagnostics(A);
    assert(remaining.length === 1 && remaining[0].message === 'second', 'other collection remains');
    assert(vscode.languages.getDiagnostics().length === 2, 'global has a and b');

    c2.clear();
    assert(changes[changes.length - 1] === 'a.py', 'clear event');
    assert(vscode.languages.getDiagnostics(A).length === 0, 'clear A');
    assert(vscode.languages.getDiagnostics().length === 1, 'only b remains');
    count = changes.length;
    c2.clear();
    assert(changes.length === count, 'empty clear silent');

    c1.set(C, [d6]);
    const d7 = new vscode.Diagnostic(
      new vscode.Range(0, 0, 0, 3),
      'two-c',
      vscode.DiagnosticSeverity.Hint
    );
    c2.set(C, [d7]);
    assert(vscode.languages.getDiagnostics(C).length === 2, 'dispose setup');
    c1.dispose();
    const afterDisposeOne = vscode.languages.getDiagnostics(C);
    assert(
      afterDisposeOne.length === 1 && afterDisposeOne[0].message === 'two-c',
      'dispose removes one collection'
    );
    assert(changes[changes.length - 1] === 'b.py,c.py', 'dispose one event');
    c2.dispose();
    assert(vscode.languages.getDiagnostics(C).length === 0, 'dispose removes all');
    assert(vscode.languages.getDiagnostics().length === 0, 'final global empty');
    assert(changes[changes.length - 1] === 'c.py', 'dispose final event');

    sub.dispose();
    vscode.window.showInformationMessage('diag:report:' + JSON.stringify({ changes: changes }));
  }));
};
"#;
    write_extension(
        &extensions_dir,
        "diag-ext",
        &json!({
            "name": "diag-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onCommand:diag.run"],
            "contributes": { "commands": [{ "command": "diag.run", "title": "Diag Run" }] }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    let (ok, error, _) = execute_command_result(&mut h, "diag.run", 41, timeout);
    assert!(ok, "diag.run failed: {error:?}");
    let report = wait_info_message(&mut h, timeout, "diag:report:");
    let report: Value =
        serde_json::from_str(report.trim_start_matches("diag:report:")).expect("diag report JSON");
    assert_eq!(
        report["changes"],
        json!([
            "a.py",
            "a.py",
            "a.py",
            "a.py",
            "b.py,c.py",
            "b.py",
            "c.py",
            "a.py",
            "a.py",
            "c.py",
            "c.py",
            "b.py,c.py",
            "c.py",
        ])
    );

    let diagnostics: Vec<(&Path, Vec<&str>)> = h
        .events
        .iter()
        .filter_map(|event| match event {
            ExtHostEvent::Diagnostics { path, diagnostics } => Some((
                path.as_path(),
                diagnostics.iter().map(|d| d.message.as_str()).collect::<Vec<_>>(),
            )),
            _ => None,
        })
        .collect();
    let first_b = diagnostics
        .iter()
        .find(|(path, _)| path.file_name().and_then(|name| name.to_str()) == Some("b.py"))
        .expect("diagnostics for b.py");
    assert_eq!(first_b.1, vec!["batch"]);
    assert!(diagnostics.iter().any(|(path, messages)| {
        path.file_name().and_then(|name| name.to_str()) == Some("a.py")
            && messages.as_slice() == ["first", "second"]
    }));
    assert!(diagnostics.iter().any(|(path, messages)| {
        path.file_name().and_then(|name| name.to_str()) == Some("c.py")
            && messages.as_slice() == ["third", "two-c"]
    }));
    for filename in ["a.py", "b.py", "c.py"] {
        let last = diagnostics
            .iter()
            .rev()
            .find(|(path, _)| path.file_name().and_then(|name| name.to_str()) == Some(filename))
            .unwrap_or_else(|| panic!("missing diagnostics events for {filename}"));
        assert!(
            last.1.is_empty(),
            "last diagnostics for {filename} should clear: {last:?}"
        );
    }
    let _ = workspace;
    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
}

#[test]
fn status_bar_payload_includes_alignment_priority_colors_and_accessibility() {
    let root = temp_root("status-bar-payload");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');

exports.activate = function (context) {
  context.subscriptions.push(vscode.commands.registerCommand('statusbar.run', function () {
    const assert = (cond, msg) => { if (!cond) throw new Error('assert: ' + msg); };
    const explicit = vscode.window.createStatusBarItem(
      'acme.status',
      vscode.StatusBarAlignment.Right,
      42
    );
    assert(explicit.id === 'acme.status', 'explicit id');
    assert(explicit.alignment === vscode.StatusBarAlignment.Right, 'explicit alignment');
    assert(explicit.priority === 42, 'explicit priority');
    explicit.name = 'Acme';
    explicit.accessibilityInformation = { label: 'Acme status', role: 'button' };
    explicit.color = new vscode.ThemeColor('statusBarItem.errorForeground');
    explicit.backgroundColor = '#112233';
    explicit.tooltip = 'Acme tooltip';
    explicit.command = 'acme.open';
    explicit.text = 'Acme $(beaker)';
    explicit.show();
    explicit.name = 'Acme Updated';
    explicit.accessibilityInformation = { label: 'Acme updated', role: 'status' };
    explicit.text = 'Acme Updated';
    explicit.dispose();

    const generated = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 7);
    assert(generated.alignment === vscode.StatusBarAlignment.Left, 'generated alignment');
    assert(generated.priority === 7, 'generated priority');
    assert(generated.id.startsWith('statusbar.'), 'generated id');
    generated.text = 'Generated';
    generated.color = '#abcdef';
    generated.show();
    generated.hide();
    generated.dispose();

    const lang = vscode.languages.createLanguageStatusItem('acme.lang', { language: 'python' });
    lang.name = 'Acme Lang';
    lang.accessibilityInformation = { label: 'Acme language status', role: 'status' };
    lang.detail = 'Lang detail';
    lang.text = 'Lang ready';
    lang.severity = vscode.LanguageStatusSeverity.Error;
    lang.busy = true;
    lang.show();
    lang.dispose();

    const other = vscode.languages.createLanguageStatusItem('acme.other', { language: 'markdown' });
    other.name = 'Other Lang';
    other.text = 'Other ready';
    other.show();
    other.dispose();

    vscode.window.showInformationMessage('statusbar:report:' + JSON.stringify({
      explicitId: explicit.id,
      generatedId: generated.id
    }));
  }));
};
"#;
    write_extension(
        &extensions_dir,
        "status-ext",
        &json!({
            "name": "status-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onCommand:statusbar.run"],
            "contributes": { "commands": [{ "command": "statusbar.run", "title": "Status Run" }] }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    let active_path = workspace.join("main.py");
    fs::write(&active_path, "print(1)
").unwrap();
    assert!(h.host.set_active_editor(Some(ActiveEditorSnapshot::new(
        &active_path,
        "python",
        "print(1)\n",
    ))));
    let (ok, error, _) = execute_command_result(&mut h, "statusbar.run", 52, timeout);
    assert!(ok, "statusbar.run failed: {error:?}");
    let report = wait_info_message(&mut h, timeout, "statusbar:report:");
    let report: Value = serde_json::from_str(report.trim_start_matches("statusbar:report:"))
        .expect("status bar report JSON");
    assert_eq!(report["explicitId"], "acme.status");
    let generated_id = report["generatedId"]
        .as_str()
        .expect("generated status bar id");
    assert!(generated_id.starts_with("statusbar."));

    let explicit_events: Vec<&ExtHostEvent> = h
        .events
        .iter()
        .filter(|event| matches!(event, ExtHostEvent::StatusBar { id, .. } if id == "acme.status"))
        .collect();
    assert!(!explicit_events.is_empty(), "expected explicit status bar events");
    let mut saw_visible_final = false;
    for event in &explicit_events {
        match event {
            ExtHostEvent::StatusBar {
                alignment, priority, ..
            } => {
                assert_eq!(*alignment, 2);
                assert_eq!(*priority, 42);
            }
            _ => unreachable!(),
        }
        if let ExtHostEvent::StatusBar {
            text,
            tooltip,
            command,
            visible,
            color,
            background_color,
            name,
            accessibility_information,
            ..
        } = event
        {
            if *visible && text == "Acme Updated" {
                assert_eq!(tooltip.as_deref(), Some("Acme tooltip"));
                assert_eq!(command.as_deref(), Some("acme.open"));
                assert_eq!(color.as_deref(), Some("statusBarItem.errorForeground"));
                assert_eq!(background_color.as_deref(), Some("#112233"));
                assert_eq!(name.as_str(), "Acme Updated");
                let accessibility = accessibility_information
                    .as_ref()
                    .expect("accessibility information");
                assert_eq!(accessibility.label, "Acme updated");
                assert_eq!(accessibility.role.as_deref(), Some("status"));
                saw_visible_final = true;
            }
        }
    }
    assert!(saw_visible_final, "final visible payload should include all fields");
    let last = explicit_events.last().unwrap();
    match last {
        ExtHostEvent::StatusBar {
            text,
            tooltip,
            command,
            visible,
            alignment,
            priority,
            color,
            background_color,
            name,
            accessibility_information,
            ..
        } => {
            assert!(!*visible);
            assert_eq!(text.as_str(), "Acme Updated");
            assert_eq!(tooltip.as_deref(), Some("Acme tooltip"));
            assert_eq!(command.as_deref(), Some("acme.open"));
            assert_eq!(*alignment, 2);
            assert_eq!(*priority, 42);
            assert_eq!(color.as_deref(), Some("statusBarItem.errorForeground"));
            assert_eq!(background_color.as_deref(), Some("#112233"));
            assert_eq!(name.as_str(), "Acme Updated");
            let accessibility = accessibility_information
                .as_ref()
                .expect("dispose accessibility information");
            assert_eq!(accessibility.label, "Acme updated");
            assert_eq!(accessibility.role.as_deref(), Some("status"));
        }
        _ => unreachable!(),
    }

    let generated_events: Vec<&ExtHostEvent> = h
        .events
        .iter()
        .filter(|event| matches!(event, ExtHostEvent::StatusBar { id, .. } if id == generated_id))
        .collect();
    assert!(!generated_events.is_empty(), "expected generated status bar events");
    assert!(generated_events.iter().any(|event| matches!(
        event,
        ExtHostEvent::StatusBar {
            text,
            visible,
            alignment,
            priority,
            color,
            name,
            accessibility_information,
            ..
        } if *visible
            && text == "Generated"
            && *alignment == 1
            && *priority == 7
            && color.as_deref() == Some("#abcdef")
            && name.is_empty()
            && accessibility_information.is_none()
    )));

    let lang_events: Vec<&ExtHostEvent> = h
        .events
        .iter()
        .filter(|event| matches!(event, ExtHostEvent::StatusBar { id, .. } if id.starts_with("langstatus.")))
        .collect();
    assert!(
        lang_events.iter().any(|event| matches!(
            event,
            ExtHostEvent::StatusBar { id, text, visible: true, alignment: 2, severity: 2, busy: true, tooltip, .. }
                if id.starts_with("langstatus.") && text == "Lang ready" && tooltip.as_deref() == Some("Lang detail")
        )),
        "matching active language status item should be visible with severity/busy: {lang_events:?}"
    );
    assert!(
        lang_events.iter().all(|event| !matches!(
            event,
            ExtHostEvent::StatusBar { text, visible: true, .. } if text == "Other ready"
        )),
        "non-matching selector item should stay hidden: {lang_events:?}"
    );
    let last_lang = lang_events
        .iter()
        .rev()
        .find(|event| matches!(event, ExtHostEvent::StatusBar { text, .. } if text == "Lang ready"))
        .expect("Acme language status events");
    match last_lang {
        ExtHostEvent::StatusBar {
            text,
            visible,
            alignment,
            priority,
            color,
            background_color,
            name,
            accessibility_information,
            severity,
            busy,
            ..
        } => {
            assert!(!*visible);
            assert_eq!(text.as_str(), "Lang ready");
            assert_eq!(*alignment, 2);
            assert_eq!(*priority, 0);
            assert_eq!(color, &None);
            assert_eq!(background_color, &None);
            assert_eq!(name.as_str(), "Acme Lang");
            assert_eq!(*severity, 2);
            assert!(*busy);
            let accessibility = accessibility_information
                .as_ref()
                .expect("language status accessibility information");
            assert_eq!(accessibility.label, "Acme language status");
            assert_eq!(accessibility.role.as_deref(), Some("status"));
        }
        _ => unreachable!(),
    }
    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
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
    assert_eq!(extensions[0].display_name, "sample-ext");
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
            let error = error.unwrap_or_default();
            assert!(error.contains("sample.hello"), "error: {error}");
            assert!(error.contains("acme.sample-ext"), "error: {error}");
            assert!(error.contains("disabled"), "error: {error}");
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

#[test]
fn tree_views_and_webview_panels_message_both_ways() {
    let root = temp_root("views-webview");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');

exports.activate = function (context) {
  const icon = context.asAbsolutePath('icon.svg');
  const rootItem = new vscode.TreeItem('Root Folder', vscode.TreeItemCollapsibleState.Collapsed);
  rootItem.id = 'root-folder';
  rootItem.description = 'folder';
  rootItem.tooltip = 'Root tooltip';
  rootItem.iconPath = icon;
  const leaf = new vscode.TreeItem('Leaf Command', vscode.TreeItemCollapsibleState.None);
  leaf.description = 'run';
  leaf.command = { command: 'demo.treePing', title: 'Tree Ping', arguments: ['leaf-arg'] };
  const childA = new vscode.TreeItem('Child A', vscode.TreeItemCollapsibleState.None);
  childA.description = 'from root';
  const childB = new vscode.TreeItem('Child B', vscode.TreeItemCollapsibleState.None);
  context.subscriptions.push(vscode.window.registerTreeDataProvider('demo.explorer', {
    onDidChangeTreeData: new vscode.EventEmitter().event,
    getTreeItem: (element) => element,
    getChildren: (element) => {
      if (!element) return [rootItem, leaf];
      if (element === rootItem) return [childA, childB];
      return [];
    },
  }));
  context.subscriptions.push(vscode.window.createTreeView('demo.main', {
    treeDataProvider: {
      getTreeItem: (element) => element,
      getChildren: (element) => element ? [] : [new vscode.TreeItem('Main Root', vscode.TreeItemCollapsibleState.None)],
    },
  }));
  context.subscriptions.push(vscode.commands.registerCommand('demo.treePing', (arg) => {
    vscode.window.showInformationMessage('tree-ping:' + arg);
  }));
  let currentPanel;
  context.subscriptions.push(vscode.commands.registerCommand('demo.openWebview', () => {
    const panel = vscode.window.createWebviewPanel('demo.panel', 'Demo Webview', vscode.ViewColumn.One, { enableScripts: true });
    currentPanel = panel;
    panel.webview.html = '<html><body><h1>Hello Webview</h1><p id="status">Waiting for click</p><button id="ping-btn" data-message="ping">Ping Extension</button></body></html>';
    panel.webview.onDidReceiveMessage((msg) => {
      vscode.window.showInformationMessage('webview-click:' + msg.type + ':' + msg.data);
      panel.webview.html = '<h1>Hello Webview</h1><p>Received: ' + msg.data + '</p>';
      panel.webview.postMessage({ type: 'pong', data: msg.data });
    });
  }));
  context.subscriptions.push(vscode.commands.registerCommand('demo.disposeWebview', () => {
    if (currentPanel) currentPanel.dispose();
  }));
};
"#;
    let ext_dir = write_extension(
        &extensions_dir,
        "views-demo",
        &json!({
            "name": "views-demo",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["onView:demo.explorer", "onCommand:demo.openWebview"],
            "contributes": {
                "commands": [
                    { "command": "demo.treePing", "title": "Tree Ping" },
                    { "command": "demo.openWebview", "title": "Open Demo Webview" },
                    { "command": "demo.disposeWebview", "title": "Dispose Demo Webview" }
                ],
                "viewsContainers": {
                    "activitybar": [
                        { "id": "demo", "title": "Demo", "icon": "icon.svg" }
                    ]
                },
                "views": {
                    "explorer": [
                        {
                            "id": "demo.explorer",
                            "name": "Demo Explorer",
                            "visibility": "collapsed",
                            "contextualTitle": "Demo Context",
                            "initialSize": 24,
                            "group": "navigation@1",
                            "remoteName": ["ssh-remote", "dev-container"],
                            "accessibilityHelpContent": "Accessibility **help**"
                        }
                    ],
                    "demo": [
                        {
                            "id": "demo.main",
                            "name": "Demo Main",
                            "visibility": "visible",
                            "remoteName": "codespaces"
                        }
                    ]
                }
            }
        }),
        "extension.js",
        source,
    );
    fs::write(
        ext_dir.join("icon.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\"><circle cx=\"8\" cy=\"8\" r=\"6\" fill=\"#4fc1ff\"/></svg>",
    )
    .unwrap();
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, _commands) = h.wait_ready(timeout);
    let ext = &extensions[0];
    assert_eq!(ext.id, "acme.views-demo");
    assert_eq!(ext.view_containers.len(), 1);
    assert_eq!(ext.view_containers[0].id, "demo");
    assert_eq!(ext.view_containers[0].title, "Demo");
    assert!(ext.view_containers[0].icon.as_ref().unwrap().ends_with("icon.svg"));
    assert_eq!(ext.views.len(), 2);
    let explorer_view = ext
        .views
        .iter()
        .find(|v| v.id == "demo.explorer")
        .expect("explorer view");
    assert_eq!(explorer_view.container, "explorer");
    assert_eq!(explorer_view.name, "Demo Explorer");
    assert_eq!(explorer_view.kind, "tree");
    assert_eq!(explorer_view.visibility.as_deref(), Some("collapsed"));
    assert_eq!(
        explorer_view.contextual_title.as_deref(),
        Some("Demo Context")
    );
    assert_eq!(explorer_view.initial_size, Some(24.0));
    assert_eq!(explorer_view.group.as_deref(), Some("navigation@1"));
    assert_eq!(
        explorer_view.remote_name,
        Some(ViewRemoteName::Many(vec![
            "ssh-remote".to_string(),
            "dev-container".to_string()
        ]))
    );
    assert_eq!(
        explorer_view.accessibility_help_content.as_deref(),
        Some("Accessibility **help**")
    );
    let custom_view = ext
        .views
        .iter()
        .find(|v| v.id == "demo.main")
        .expect("custom view");
    assert_eq!(custom_view.container, "demo");
    assert_eq!(custom_view.visibility.as_deref(), Some("visible"));
    assert_eq!(
        custom_view.remote_name,
        Some(ViewRemoteName::One("codespaces".to_string()))
    );

    // Requesting tree children lazily activates the extension via onView and
    // serializes TreeItem fields.
    assert!(h.host.request_tree_children("demo.explorer", None, 41));
    let children = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::TreeChildren { request_id: 41, .. })
        })
        .expect("tree children response");
    let root_handle = match children {
        ExtHostEvent::TreeChildren {
            view_id,
            parent,
            items,
            error,
            ..
        } => {
            assert_eq!(view_id, "demo.explorer");
            assert_eq!(parent, None);
            assert!(error.is_none());
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].label, "Root Folder");
            assert_eq!(items[0].description.as_deref(), Some("folder"));
            assert_eq!(items[0].tooltip.as_deref(), Some("Root tooltip"));
            assert_eq!(items[0].collapsible_state, 1);
            assert_eq!(items[0].id.as_deref(), Some("root-folder"));
            assert!(items[0].icon.as_deref().unwrap().ends_with("icon.svg"));
            assert_eq!(items[1].label, "Leaf Command");
            let cmd = items[1].command.as_ref().expect("tree command");
            assert_eq!(cmd.command, "demo.treePing");
            assert_eq!(cmd.title, "Tree Ping");
            assert_eq!(cmd.arguments, vec![json!("leaf-arg")]);
            items[0].handle.clone()
        }
        other => unreachable!("{other:?}"),
    };

    // Ask for children of the expanded root element.
    assert!(h
        .host
        .request_tree_children("demo.explorer", Some(&root_handle), 42));
    let nested = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::TreeChildren { request_id: 42, .. })
        })
        .expect("nested tree children");
    match nested {
        ExtHostEvent::TreeChildren { parent, items, .. } => {
            assert_eq!(parent.as_deref(), Some(root_handle.as_str()));
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].label, "Child A");
            assert_eq!(items[0].description.as_deref(), Some("from root"));
            assert_eq!(items[1].label, "Child B");
        }
        other => unreachable!("{other:?}"),
    }

    // Command arguments forwarded from a TreeItem.command work too.
    assert!(h.host.execute_command_with_args(
        "demo.treePing",
        vec![json!("leaf-arg")],
        43
    ));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "tree-ping:leaf-arg")
    })
    .expect("tree command should receive its argument");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 43, .. })
    });

    // Create a webview panel from an extension command.
    assert!(h.host.execute_command("demo.openWebview", 44));
    let created = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::WebviewCreated { .. }))
        .expect("webviewCreated event");
    let panel_id = match created {
        ExtHostEvent::WebviewCreated {
            panel_id,
            view_type,
            title,
        } => {
            assert_eq!(view_type, "demo.panel");
            assert_eq!(title, "Demo Webview");
            panel_id
        }
        other => unreachable!("{other:?}"),
    };
    let initial_html = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::WebviewUpdate { panel_id: id, html } if id == &panel_id && html.contains("Hello Webview"))
        })
        .expect("initial webview html");
    match initial_html {
        ExtHostEvent::WebviewUpdate { html, .. } => {
            assert!(html.contains("data-message=\"ping\""));
        }
        other => unreachable!("{other:?}"),
    }

    // Workbench -> extension message; extension replies with postMessage and
    // updates the HTML.
    assert!(h
        .host
        .webview_message(&panel_id, json!({"type": "click", "id": "ping-btn", "data": "ping"})));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "webview-click:click:ping")
    })
    .expect("extension should receive webview message");
    let pong = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::WebviewPostMessage { panel_id: id, .. } if id == &panel_id)
        })
        .expect("extension postMessage event");
    match pong {
        ExtHostEvent::WebviewPostMessage { message, .. } => {
            assert_eq!(message, json!({"type": "pong", "data": "ping"}));
        }
        other => unreachable!("{other:?}"),
    }
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewUpdate { panel_id: id, html } if id == &panel_id && html.contains("Received: ping"))
    })
    .expect("extension should update webview html");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 44, .. })
    });

    // Extension can dispose its panel.
    assert!(h.host.execute_command("demo.disposeWebview", 45));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewDispose { panel_id: id } if id == &panel_id)
    })
    .expect("dispose should notify workbench");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 45, .. })
    });

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn workbench_view_commands_emit_focus_events_and_recent_workspaces() {
    let root = temp_root("view-focus");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('demo.focus', async () => {
    await vscode.commands.executeCommand('demo.sidebar.view.focus');
    await vscode.commands.executeCommand('demo.graph.focus', { preserveFocus: true });
    await vscode.commands.executeCommand('workbench.view.extension.demoSidebar');
    await vscode.commands.executeCommand('workbench.view.scm', { preserveFocus: true });
    const recent = await vscode.commands.executeCommand('_workbench.getRecentlyOpened');
    vscode.window.showInformationMessage('recent:' + JSON.stringify(recent));
    return recent;
  });
};
"#;
    write_extension(
        &extensions_dir,
        "view-focus",
        &json!({
            "name": "view-focus",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onCommand:demo.focus"],
            "contributes": {
                "commands": [{ "command": "demo.focus", "title": "Focus Views" }],
                "viewsContainers": {
                    "activitybar": [{ "id": "demoSidebar", "title": "Demo Sidebar" }]
                },
                "views": {
                    "demoSidebar": [
                        { "id": "demo.sidebar.view", "name": "Sidebar View" }
                    ],
                    "explorer": [
                        { "id": "demo.graph", "name": "Graph", "type": "webview" }
                    ]
                }
            }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    assert!(h.host.execute_command("demo.focus", 71));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::FocusView { view_id, preserve_focus }
            if view_id == "demo.sidebar.view" && !preserve_focus)
    })
    .expect("view focus should emit focusView");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::FocusView { view_id, preserve_focus }
            if view_id == "demo.graph" && *preserve_focus)
    })
    .expect("preserveFocus should be forwarded on focusView");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::FocusViewContainer { container_id, preserve_focus }
            if container_id == "demoSidebar" && !preserve_focus)
    })
    .expect("container focus should emit focusViewContainer");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::FocusViewContainer { container_id, preserve_focus }
            if container_id == "scm" && *preserve_focus)
    })
    .expect("built-in container focus should emit focusViewContainer");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "recent:{\"workspaces\":[]}")
    })
    .expect("_workbench.getRecentlyOpened should resolve with empty workspaces");
    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 71, .. })
        })
        .expect("focus command should finish");
    match result {
        ExtHostEvent::CommandResult {
            ok, result, error, ..
        } => {
            assert!(ok, "error: {error:?}");
            assert_eq!(result, Some(json!({ "workspaces": [] })));
        }
        other => unreachable!("{other:?}"),
    }

    // Workbench-initiated execution through handleExecuteCommand handles
    // synthetic view commands too.
    assert!(h.host.execute_command("workbench.view.debug", 72));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::FocusViewContainer { container_id, preserve_focus }
            if container_id == "debug" && !preserve_focus)
    })
    .expect("workbench command should emit focusViewContainer");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 72, ok: true, .. })
    })
    .expect("workbench command should acknowledge");
    assert!(h.host.execute_command("_workbench.getRecentlyOpened", 73));
    let recent = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 73, .. })
        })
        .expect("recently opened command result");
    match recent {
        ExtHostEvent::CommandResult { ok, result, .. } => {
            assert!(ok);
            assert_eq!(result, Some(json!({ "workspaces": [] })));
        }
        other => unreachable!("{other:?}"),
    }

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn webview_view_providers_resolve_lazily_and_message_both_ways() {
    let root = temp_root("webview-view");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');
let providerRegistration;
exports.activate = function () {
  providerRegistration = vscode.window.registerWebviewViewProvider('demo.webviewView', {
    async resolveWebviewView(webviewView, context, token) {
      webviewView.webview.options = { enableScripts: true };
      webviewView.title = 'Demo Webview View';
      webviewView.description = 'Resolved provider view';
      webviewView.webview.onDidReceiveMessage((msg) => {
        vscode.window.showInformationMessage('view-msg:' + msg.type + ':' + msg.data);
        webviewView.webview.html = '<h1>View Updated</h1><p>Got ' + msg.data + '</p>';
        webviewView.webview.postMessage({ type: 'view-pong', data: msg.data });
      });
      webviewView.onDidDispose(() => {
        vscode.window.showInformationMessage('view-disposed');
      });
      await new Promise((resolve) => setTimeout(resolve, 20));
      webviewView.webview.html = '<html><body><h1>View Content</h1><button id="view-ping" data-message="ping">Ping View</button></body></html>';
      vscode.window.showInformationMessage(
        'view-resolved:' + webviewView.viewType + ':' + webviewView.visible + ':' + webviewView.title
      );
      webviewView.show();
    },
  });
  vscode.commands.registerCommand('demo.disposeViewProvider', () => {
    if (providerRegistration) providerRegistration.dispose();
  });
};
"#;
    write_extension(
        &extensions_dir,
        "webview-view",
        &json!({
            "name": "webview-view",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onView:demo.webviewView"],
            "contributes": {
                "commands": [{ "command": "demo.disposeViewProvider", "title": "Dispose View Provider" }],
                "views": {
                    "explorer": [
                        { "id": "demo.webviewView", "name": "Demo Webview View", "type": "webview" }
                    ]
                }
            }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, _) = h.wait_ready(timeout);
    assert_eq!(extensions[0].views[0].kind, "webview");
    // No provider exists until the view is resolved.
    assert!(h.host.resolve_webview_view("demo.webviewView"));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewViewUpdate { view_id, html } if view_id == "demo.webviewView" && html.contains("View Content"))
    })
    .expect("webview view html update");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "view-resolved:demo.webviewView:true:Demo Webview View")
    })
    .expect("provider should see WebviewView fields");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewViewShow { view_id } if view_id == "demo.webviewView")
    })
    .expect("webviewView.show should emit show event");

    assert!(h
        .host
        .webview_view_message("demo.webviewView", json!({"type": "click", "id": "view-ping", "data": "ping"})));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "view-msg:click:ping")
    })
    .expect("extension receives webview view message");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewViewPostMessage { view_id, message }
            if view_id == "demo.webviewView" && *message == json!({"type": "view-pong", "data": "ping"}))
    })
    .expect("webview view postMessage event");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewViewUpdate { view_id, html } if view_id == "demo.webviewView" && html.contains("View Updated"))
    })
    .expect("webview view html update after message");

    assert!(h.host.execute_command("demo.disposeViewProvider", 9));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "view-disposed")
    })
    .expect("provider disposal should dispose the WebviewView");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 9, .. })
    });

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn uri_handlers_activate_lazily_and_receive_parsed_uris() {
    let root = temp_root("uri-handler");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');
let registration;
exports.activate = function () {
  registration = vscode.window.registerUriHandler({
    async handleUri(uri) {
      await new Promise((resolve) => setTimeout(resolve, 10));
      vscode.window.showInformationMessage(
        'uri:' +
          uri.scheme +
          ':' +
          uri.authority +
          ':' +
          uri.path +
          ':' +
          uri.query +
          ':' +
          uri.fragment +
          ':' +
          uri.toString()
      );
    },
  });
  vscode.commands.registerCommand('demo.disposeUriHandler', () => {
    if (registration) registration.dispose();
  });
};
"#;
    write_extension(
        &extensions_dir,
        "uri-demo",
        &json!({
            "name": "uri-demo",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onUri"],
            "contributes": {
                "commands": [
                    { "command": "demo.disposeUriHandler", "title": "Dispose URI Handler" }
                ]
            }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);
    assert!(h
        .host
        .handle_uri("bucode://acme/auth/callback?code=abc&state=1#frag"));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text
            == "uri:bucode:acme:/auth/callback:code=abc&state=1:frag:bucode://acme/auth/callback?code=abc&state=1#frag")
    })
    .expect("URI handler should receive the parsed URI");

    assert!(h.host.execute_command("demo.disposeUriHandler", 51));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 51, .. })
    });
    assert!(h.host.handle_uri("bucode://acme/after-dispose"));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Log { message } if message.contains("no URI handler registered"))
    })
    .expect("disposed URI handler should not be called");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn webview_panel_serializers_restore_panels_and_can_be_disposed() {
    let root = temp_root("webview-serializer");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');
let serializerRegistration;
exports.activate = function () {
  serializerRegistration = vscode.window.registerWebviewPanelSerializer('demo.serializer', {
    async deserializeWebviewPanel(panel, state) {
      vscode.window.showInformationMessage(
        'restored:' + panel.viewType + ':' + state.count + ':' + panel.title
      );
      panel.title = 'Restored ' + state.count;
      panel.webview.html = '<h1>Restored ' + state.count + '</h1><button id="restored-btn">Count</button>';
      panel.webview.onDidReceiveMessage((msg) => {
        panel.webview.html = '<h1>Count ' + msg.value + '</h1>';
        panel.webview.postMessage({ type: 'restored-pong', value: msg.value });
      });
    },
  });
  vscode.commands.registerCommand('demo.disposeSerializer', () => {
    if (serializerRegistration) serializerRegistration.dispose();
  });
};
"#;
    write_extension(
        &extensions_dir,
        "serializer-demo",
        &json!({
            "name": "serializer-demo",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onWebviewPanel:demo.serializer"],
            "contributes": {
                "commands": [
                    { "command": "demo.disposeSerializer", "title": "Dispose Serializer" }
                ]
            }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);
    assert!(h
        .host
        .restore_webview_panel("webview-restored-1", "demo.serializer", "Old Title", json!({"count": 3})));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "restored:demo.serializer:3:Old Title")
    })
    .expect("serializer should be activated and receive state");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewUpdate { panel_id, html }
            if panel_id == "webview-restored-1" && html.contains("Restored 3"))
    })
    .expect("restored panel html update should keep the supplied panel id");

    assert!(h.host.webview_message(
        "webview-restored-1",
        json!({"type": "inc", "value": 4})
    ));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewUpdate { panel_id, html }
            if panel_id == "webview-restored-1" && html.contains("Count 4"))
    })
    .expect("messages should reach the restored panel");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewPostMessage { panel_id, message }
            if panel_id == "webview-restored-1" && *message == json!({"type": "restored-pong", "value": 4}))
    })
    .expect("restored panel postMessage should reach the parent");

    assert!(h.host.execute_command("demo.disposeSerializer", 61));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 61, .. })
    });
    assert!(h
        .host
        .restore_webview_panel("webview-restored-2", "demo.serializer", "No Serializer", json!({})));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Log { message } if message.contains("no webview panel serializer registered"))
    })
    .expect("disposed serializer should not restore panels");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn task_providers_fetch_and_execute_shell_and_process_tasks() {
    let root = temp_root("tasks");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let provider_source = r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.tasks.registerTaskProvider('demo', {
    provideTasks() {
      const root = vscode.workspace.workspaceFolders[0].uri.fsPath;
      const build = new vscode.Task(
        { type: 'demo', label: 'build' },
        vscode.TaskScope.Workspace,
        'Build Demo',
        'demo',
        new vscode.ShellExecution('echo', ['build', 'with space'], { cwd: root, env: { DEMO: 'yes' } }),
        '$demo'
      );
      build.group = vscode.TaskGroup.Build;
      build.detail = 'Builds demo';
      const proc = new vscode.Task(
        { type: 'demo', label: 'proc' },
        vscode.TaskScope.Workspace,
        'Process Demo',
        'demo',
        new vscode.ProcessExecution('/bin/echo', ['hello'], { env: { PROC: '1' } })
      );
      proc.isBackground = true;
      return [build, proc];
    },
    resolveTask(task) {
      return task;
    },
  });
};
"#;
    write_extension(
        &extensions_dir,
        "task-provider",
        &json!({
            "name": "task-provider",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onTaskType:demo"],
            "contributes": {}
        }),
        "index.js",
        provider_source,
    );
    let runner_source = r#"
const vscode = require('vscode');
exports.activate = function () {
  const started = [];
  const ended = [];
  let firstExecution;
  let secondExecution;
  vscode.tasks.onDidStartTask((e) => {
    started.push(e.execution.task.name);
    const group = e.execution.task.group ? e.execution.task.group.id : '-';
    const detail = e.execution.task.detail || 'none';
    vscode.window.showInformationMessage('task-start:' + e.execution.task.name + ':' + group + ':' + detail);
  });
  vscode.tasks.onDidEndTask((e) => {
    ended.push(e.execution.task.name);
    vscode.window.showInformationMessage(
      'task-end:' + e.execution.task.name + ':' + started.length + ':' + ended.length
    );
  });
  vscode.commands.registerCommand('demo.runTasks', async () => {
    const provider = vscode.extensions.getExtension('acme.task-provider');
    vscode.window.showInformationMessage('provider-before:' + provider.isActive);
    const tasks = await vscode.tasks.fetchTasks({ type: 'demo' });
    vscode.window.showInformationMessage(
      'tasks:' +
        tasks
          .map(
            (t) =>
              t.name +
              '/' +
              (t.group ? t.group.id : '-') +
              '/' +
              (t.detail || 'none') +
              '/' +
              t.problemMatchers.join('|') +
              '/' +
              t.isBackground
          )
          .join(',')
    );
    vscode.window.showInformationMessage('provider-after:' + provider.isActive);
    firstExecution = await vscode.tasks.executeTask(tasks[0]);
    vscode.window.showInformationMessage(
      'active:' + vscode.tasks.taskExecutions.length + ':' + firstExecution.task.name
    );
    secondExecution = await vscode.tasks.executeTask(tasks[1]);
    vscode.window.showInformationMessage(
      'active2:' + vscode.tasks.taskExecutions.length + ':' + secondExecution.task.name
    );
  });
  vscode.commands.registerCommand('demo.terminateFirst', () => {
    if (firstExecution) firstExecution.terminate();
  });
  vscode.commands.registerCommand('demo.disposeTaskProvider', async () => {
    const provider = vscode.extensions.getExtension('acme.task-provider');
    vscode.window.showInformationMessage('provider-active:' + provider.isActive);
    // Disposing happens through the provider command registered below.
    await vscode.commands.executeCommand('demo.disposeProviderRegistration');
    const remaining = await vscode.tasks.fetchTasks({ type: 'demo' });
    vscode.window.showInformationMessage('after-dispose:' + remaining.length);
  });
};
"#;
    // Add provider disposal command to the provider extension.
    let mut provider_with_dispose = provider_source.replace(
        "  vscode.tasks.registerTaskProvider('demo', {",
        "  const registration = vscode.tasks.registerTaskProvider('demo', {"
    );
    provider_with_dispose = provider_with_dispose.replace(
        "    resolveTask(task) {\n      return task;\n    },\n  });",
        "    resolveTask(task) {\n      return task;\n    },\n  });\n  vscode.commands.registerCommand('demo.disposeProviderRegistration', () => registration.dispose());"
    );
    // Overwrite provider extension with disposal command registered.
    write_extension(
        &extensions_dir,
        "task-provider",
        &json!({
            "name": "task-provider",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onTaskType:demo"],
            "contributes": {}
        }),
        "index.js",
        &provider_with_dispose,
    );
    write_extension(
        &extensions_dir,
        "task-runner",
        &json!({
            "name": "task-runner",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": [
                "onCommand:demo.runTasks",
                "onCommand:demo.terminateFirst",
                "onCommand:demo.disposeTaskProvider"
            ],
            "contributes": {
                "commands": [
                    { "command": "demo.runTasks", "title": "Run Tasks" },
                    { "command": "demo.terminateFirst", "title": "Terminate First Task" },
                    { "command": "demo.disposeTaskProvider", "title": "Dispose Task Provider" }
                ]
            }
        }),
        "index.js",
        runner_source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);
    assert!(h.host.execute_command("demo.runTasks", 71));

    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "provider-before:false")
    })
    .expect("task provider extension starts inactive");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. }
            if text == "tasks:Build Demo/build/Builds demo/$demo/false,Process Demo/-/none//true")
    })
    .expect("fetchTasks should return provider tasks");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "provider-after:true")
    })
    .expect("fetchTasks should activate onTaskType extensions");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. }
            if text == "task-start:Build Demo:build:Builds demo")
    })
    .expect("shell task start event");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. }
            if text == "task-start:Process Demo:-:none")
    })
    .expect("process task start event");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "active2:2:Process Demo")
    })
    .expect("both task executions should be tracked");

    let build_id = match h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::TerminalCreate { name, .. } if name == "Build Demo")
        })
        .expect("shell task terminal")
    {
        ExtHostEvent::TerminalCreate {
            id, cwd, env, ..
        } => {
            assert_eq!(cwd.as_deref(), Some(workspace.as_path()));
            assert_eq!(env.get("DEMO").map(String::as_str), Some("yes"));
            id
        }
        _ => unreachable!(),
    };
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalSendText { text, .. } if text == "echo build 'with space'")
    })
    .expect("shell task command sent to terminal");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalCreate { name, shell_path, shell_args, env, .. }
            if name == "Process Demo"
                && shell_path.as_deref() == Some("/bin/echo")
                && shell_args == &vec!["hello".to_string()]
                && env.get("PROC").map(String::as_str) == Some("1"))
    })
    .expect("process task terminal");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalShow { .. })
    })
    .expect("task terminals should be revealed");

    assert!(h.host.execute_command("demo.terminateFirst", 72));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalDispose { id } if *id == build_id)
    })
    .expect("terminating task should dispose its terminal");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "task-end:Build Demo:2:1")
    })
    .expect("task end event after termination");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 72, ok: true, .. })
    });

    assert!(h.host.execute_command("demo.disposeTaskProvider", 73));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "provider-active:true")
    })
    .expect("provider stays active after registration disposal");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "after-dispose:0")
    })
    .expect("disposed task provider should stop returning tasks");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 73, ok: true, .. })
    });

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn terminal_profile_providers_launch_lazily_and_can_be_disposed() {
    let root = temp_root("terminal-profile");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let provider_source = r#"
const vscode = require('vscode');
let registration;
exports.activate = function () {
  registration = vscode.window.registerTerminalProfileProvider('acme.shell', {
    async provideTerminalProfile(token) {
      await new Promise((resolve) => setTimeout(resolve, 10));
      vscode.window.showInformationMessage(
        'profile-request:' + token.isCancellationRequested
      );
      return new vscode.TerminalProfile({
        name: 'Demo Profile',
        shellPath: '/bin/sh',
        shellArgs: ['-l'],
        cwd: vscode.workspace.workspaceFolders[0].uri,
        env: { PROFILE_MARK: 'ok' },
      });
    },
  });
  vscode.commands.registerCommand('provider.disposeProfile', () => registration.dispose());
};
"#;
    write_extension(
        &extensions_dir,
        "profile-demo",
        &json!({
            "name": "profile-demo",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onTerminalProfile:acme.shell"],
            "contributes": {
                "commands": [
                    { "command": "provider.disposeProfile", "title": "Dispose Profile" }
                ]
            }
        }),
        "index.js",
        provider_source,
    );
    let observer_source = r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('demo.profileActive', () => {
    const ext = vscode.extensions.getExtension('acme.profile-demo');
    vscode.window.showInformationMessage('profile-active:' + ext.isActive);
  });
  vscode.commands.registerCommand('demo.disposeProfile', async () => {
    await vscode.commands.executeCommand('provider.disposeProfile');
    vscode.window.showInformationMessage('profile-disposed');
  });
};
"#;
    write_extension(
        &extensions_dir,
        "profile-observer",
        &json!({
            "name": "profile-observer",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": [
                "onCommand:demo.profileActive",
                "onCommand:demo.disposeProfile"
            ],
            "contributes": {
                "commands": [
                    { "command": "demo.profileActive", "title": "Profile Active" },
                    { "command": "demo.disposeProfile", "title": "Dispose Profile" }
                ]
            }
        }),
        "index.js",
        observer_source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);

    assert!(h.host.execute_command("demo.profileActive", 81));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "profile-active:false")
    })
    .expect("profile provider extension should start inactive");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 81, ok: true, .. })
    });

    assert!(h.host.launch_terminal_profile("acme.shell"));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "profile-request:false")
    })
    .expect("profile provider should resolve");
    h.wait_for(timeout, |e| {
        matches!(
            e,
            ExtHostEvent::TerminalCreate {
                name,
                cwd,
                shell_path,
                shell_args,
                env,
                ..
            } if name == "Demo Profile"
                && cwd.as_deref() == Some(workspace.as_path())
                && shell_path.as_deref() == Some("/bin/sh")
                && shell_args == &vec!["-l".to_string()]
                && env.get("PROFILE_MARK").map(String::as_str) == Some("ok")
        )
    })
    .expect("terminal profile should create a terminal with provider options");
    h.wait_for(timeout, |e| matches!(e, ExtHostEvent::TerminalShow { .. }))
        .expect("launched profile terminal should be shown");

    assert!(h.host.execute_command("demo.profileActive", 82));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "profile-active:true")
    })
    .expect("launching a profile should activate its extension");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 82, ok: true, .. })
    });

    assert!(h.host.execute_command("demo.disposeProfile", 83));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "profile-disposed")
    })
    .expect("observer should dispose the provider registration");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 83, ok: true, .. })
    });
    assert!(h.host.launch_terminal_profile("acme.shell"));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Log { message }
            if message.contains("no terminal profile provider registered for acme.shell"))
    })
    .expect("disposed profile provider should log a missing-provider error");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn pseudoterminal_terminals_forward_open_input_resize_and_close() {
    let root = temp_root("pseudoterminal");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');
let current;
let second;
exports.activate = function () {
  vscode.window.onDidCloseTerminal((t) => {
    const code = t.exitStatus && typeof t.exitStatus.code === 'number' ? t.exitStatus.code : 'none';
    vscode.window.showInformationMessage('closed-terminal:' + t.name + ':' + code);
  });
  vscode.commands.registerCommand('demo.startPty', () => {
    const write = new vscode.EventEmitter();
    const close = new vscode.EventEmitter();
    const name = new vscode.EventEmitter();
    current = vscode.window.createTerminal({
      name: 'Pty Demo',
      pty: {
        onDidWrite: write.event,
        onDidClose: close.event,
        onDidChangeName: name.event,
        open(initial) {
          vscode.window.showInformationMessage(
            'pty-open:' + initial.columns + 'x' + initial.rows
          );
          write.fire('hello pty\r\n');
        },
        close() {
          vscode.window.showInformationMessage('pty-close-called');
        },
        handleInput(data) {
          vscode.window.showInformationMessage('pty-input:' + JSON.stringify(data));
          write.fire('echo:' + data);
        },
        setDimensions(d) {
          vscode.window.showInformationMessage('pty-dims:' + d.columns + 'x' + d.rows);
        },
      },
    });
    vscode.commands.registerCommand('demo.ptySendText', () => {
      current.sendText('typed', false);
    });
    vscode.commands.registerCommand('demo.ptyRename', () => {
      name.fire('Renamed Pty');
      vscode.window.showInformationMessage('pty-name:' + current.name);
    });
    vscode.commands.registerCommand('demo.ptyFinish', () => close.fire(7));
    vscode.commands.registerCommand('demo.startSecondPty', () => {
      second = vscode.window.createTerminal({
        name: 'Second Pty',
        pty: {
          onDidWrite: new vscode.EventEmitter().event,
          open() {
            vscode.window.showInformationMessage('second-open');
          },
          close() {
            vscode.window.showInformationMessage('second-close-called');
          },
        },
      });
      second.show();
    });
    current.show();
  });
};
"#;
    write_extension(
        &extensions_dir,
        "pty-demo",
        &json!({
            "name": "pty-demo",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onCommand:demo.startPty"],
            "contributes": {
                "commands": [
                    { "command": "demo.startPty", "title": "Start Pty" },
                    { "command": "demo.ptySendText", "title": "Pty Send Text" },
                    { "command": "demo.ptyRename", "title": "Pty Rename" },
                    { "command": "demo.ptyFinish", "title": "Pty Finish" },
                    { "command": "demo.startSecondPty", "title": "Start Second Pty" }
                ]
            }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);

    assert!(h.host.execute_command("demo.startPty", 91));
    let pty_id = match h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::TerminalCreate { name, pty: true, .. } if name == "Pty Demo")
        })
        .expect("pty terminal create event")
    {
        ExtHostEvent::TerminalCreate { id, .. } => id,
        other => unreachable!("unexpected: {other:?}"),
    };
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalShow { id, .. } if *id == pty_id)
    })
    .expect("pty terminal show event");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 91, ok: true, .. })
    });

    assert!(h.host.terminal_pty_open(pty_id, 24, 80));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "pty-open:80x24")
    })
    .expect("pty open receives initial dimensions");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalPtyWrite { id, data } if *id == pty_id && data == "hello pty\r\n")
    })
    .expect("pty onDidWrite output should reach the parent");

    assert!(h.host.terminal_pty_input(pty_id, "ping"));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "pty-input:\"ping\"")
    })
    .expect("parent input should reach pty handleInput");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalPtyWrite { id, data } if *id == pty_id && data == "echo:ping")
    })
    .expect("pty echo should reach the parent");

    assert!(h.host.terminal_pty_resize(pty_id, 30, 100));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "pty-dims:100x30")
    })
    .expect("resize should reach pty setDimensions");

    assert!(h.host.execute_command("demo.ptySendText", 92));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "pty-input:\"typed\"")
    })
    .expect("Terminal.sendText on a pty terminal goes to handleInput");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalPtyWrite { id, data } if *id == pty_id && data == "echo:typed")
    })
    .expect("pty response to sendText");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 92, ok: true, .. })
    });

    assert!(h.host.execute_command("demo.ptyRename", 93));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "pty-name:Renamed Pty")
    })
    .expect("onDidChangeName should update terminal.name");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 93, ok: true, .. })
    });

    assert!(h.host.execute_command("demo.ptyFinish", 94));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalPtyExit { id, code: Some(7) } if *id == pty_id)
    })
    .expect("pty closeEmitter should notify parent with exit code");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "closed-terminal:Renamed Pty:7")
    })
    .expect("onDidCloseTerminal should fire with exit status");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 94, ok: true, .. })
    });

    assert!(h.host.execute_command("demo.startSecondPty", 95));
    let second_id = match h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::TerminalCreate { name, pty: true, .. } if name == "Second Pty")
        })
        .expect("second pty create")
    {
        ExtHostEvent::TerminalCreate { id, .. } => id,
        other => unreachable!("unexpected: {other:?}"),
    };
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalShow { id, .. } if *id == second_id)
    })
    .expect("second pty show");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 95, ok: true, .. })
    });
    assert!(h.host.terminal_pty_open(second_id, 20, 60));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "second-open")
    })
    .expect("second pty open");
    assert!(h.host.terminal_pty_close(second_id));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "second-close-called")
    })
    .expect("parent close should call pty.close");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "closed-terminal:Second Pty:none")
    })
    .expect("parent close should fire onDidCloseTerminal");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn custom_execution_tasks_run_pseudoterminal_and_report_exit_code() {
    let root = temp_root("custom-execution-task");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let source = r#"
const vscode = require('vscode');
let closeEmitter;
exports.activate = function () {
  vscode.tasks.registerTaskProvider('custom', {
    provideTasks() {
      return [
        new vscode.Task(
          { type: 'custom', label: 'custom' },
          vscode.TaskScope.Workspace,
          'Custom Task',
          'custom',
          new vscode.CustomExecution(async (definition) => {
            const writeEmitter = new vscode.EventEmitter();
            closeEmitter = new vscode.EventEmitter();
            vscode.window.showInformationMessage('custom-callback:' + definition.label);
            return {
              onDidWrite: writeEmitter.event,
              onDidClose: closeEmitter.event,
              open(dimensions) {
                vscode.window.showInformationMessage(
                  'custom-open:' + dimensions.columns + 'x' + dimensions.rows
                );
                writeEmitter.fire('custom running\r\n');
              },
              close() {
                vscode.window.showInformationMessage('custom-pty-close');
              },
              handleInput(data) {
                writeEmitter.fire('got:' + data);
              },
            };
          })
        ),
      ];
    },
  });
  vscode.tasks.onDidStartTask((e) => {
    vscode.window.showInformationMessage('custom-start:' + e.execution.task.name);
  });
  vscode.tasks.onDidEndTaskProcess((e) => {
    vscode.window.showInformationMessage(
      'custom-end:' + e.execution.task.name + ':' + (e.exitCode === undefined ? 'undef' : e.exitCode)
    );
  });
  vscode.commands.registerCommand('demo.runCustom', async () => {
    const tasks = await vscode.tasks.fetchTasks({ type: 'custom' });
    await vscode.tasks.executeTask(tasks[0]);
    vscode.window.showInformationMessage('custom-active:' + vscode.tasks.taskExecutions.length);
  });
  vscode.commands.registerCommand('demo.finishCustom', () => {
    if (closeEmitter) closeEmitter.fire(3);
  });
  vscode.commands.registerCommand('demo.customCount', () => {
    vscode.window.showInformationMessage('custom-count:' + vscode.tasks.taskExecutions.length);
  });
};
"#;
    write_extension(
        &extensions_dir,
        "custom-task",
        &json!({
            "name": "custom-task",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": [
                "onCommand:demo.runCustom",
                "onCommand:demo.finishCustom",
                "onCommand:demo.customCount"
            ],
            "contributes": {
                "commands": [
                    { "command": "demo.runCustom", "title": "Run Custom" },
                    { "command": "demo.finishCustom", "title": "Finish Custom" },
                    { "command": "demo.customCount", "title": "Custom Count" }
                ]
            }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);

    assert!(h.host.execute_command("demo.runCustom", 101));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "custom-callback:custom")
    })
    .expect("custom execution callback should receive the task definition");
    let pty_id = match h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::TerminalCreate { name, pty: true, .. } if name == "Custom Task")
        })
        .expect("custom task pty terminal create")
    {
        ExtHostEvent::TerminalCreate { id, .. } => id,
        other => unreachable!("unexpected: {other:?}"),
    };
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalShow { id, .. } if *id == pty_id)
    })
    .expect("custom task terminal show");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "custom-start:Custom Task")
    })
    .expect("custom task start event");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "custom-active:1")
    })
    .expect("custom task execution should be tracked as active");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 101, ok: true, .. })
    });

    assert!(h.host.terminal_pty_open(pty_id, 24, 80));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "custom-open:80x24")
    })
    .expect("custom pty open");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalPtyWrite { id, data } if *id == pty_id && data == "custom running\r\n")
    })
    .expect("custom pty output");
    assert!(h.host.terminal_pty_input(pty_id, "q"));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalPtyWrite { id, data } if *id == pty_id && data == "got:q")
    })
    .expect("custom pty input");

    assert!(h.host.execute_command("demo.finishCustom", 102));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::TerminalPtyExit { id, code: Some(3) } if *id == pty_id)
    })
    .expect("custom pty close code should reach parent");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "custom-end:Custom Task:3")
    })
    .expect("custom task process end event should carry exit code");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 102, ok: true, .. })
    });

    assert!(h.host.execute_command("demo.customCount", 103));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "custom-count:0")
    })
    .expect("finished custom task should be removed from active executions");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 103, ok: true, .. })
    });

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn custom_editor_providers_resolve_text_and_custom_documents_lazily() {
    let root = temp_root("custom-editors");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let text_file = workspace.join("note.demo");
    let doc_file = workspace.join("blob.bin");
    fs::write(&text_file, "hello editor\n").unwrap();
    fs::write(&doc_file, b"binary-ish").unwrap();
    let provider_source = r#"
const vscode = require('vscode');
let textReg;
let customReg;
let openCalls = 0;
let disposedCalls = 0;
exports.activate = function () {
  textReg = vscode.window.registerCustomEditorProvider('demo.textEditor', {
    resolveCustomTextEditor(document, panel, token) {
      vscode.window.showInformationMessage(
        'text-resolve:' + document.languageId + ':' + document.getText().trim() + ':' +
        panel.viewType + ':' + panel.title + ':' + token.isCancellationRequested
      );
      panel.webview.html = '<h1>Text ' + document.getText().trim() + '</h1>';
      panel.webview.onDidReceiveMessage((msg) => {
        if (msg && msg.type === 'ping') {
          panel.webview.html = '<h1>Pong ' + msg.value + '</h1>';
          panel.webview.postMessage({ type: 'pong', value: msg.value });
        }
      });
      panel.onDidDispose(() => {
        vscode.window.showInformationMessage('text-disposed:' + token.isCancellationRequested);
      });
    },
  }, { webviewOptions: { retainContextWhenHidden: true } });
  customReg = vscode.window.registerCustomEditorProvider('demo.customEditor', {
    async openCustomDocument(uri, context, token) {
      openCalls += 1;
      await new Promise((resolve) => setTimeout(resolve, 5));
      vscode.window.showInformationMessage(
        'custom-doc-open:' + openCalls + ':' + context.backupId
      );
      return {
        uri,
        dispose() {
          disposedCalls += 1;
          vscode.window.showInformationMessage(
            'custom-doc-disposed:' + uri.fsPath + ':' + disposedCalls
          );
        },
      };
    },
    resolveCustomEditor(document, panel, token) {
      vscode.window.showInformationMessage(
        'custom-resolve:' + openCalls + ':' + document.uri.fsPath + ':' +
        panel.viewType + ':' + token.isCancellationRequested
      );
      panel.webview.html = '<h1>Custom ' + document.uri.fsPath + '</h1>';
      panel.webview.onDidReceiveMessage((msg) => {
        if (msg && msg.type === 'echo') {
          panel.webview.postMessage({ type: 'echoed', value: msg.value });
        }
      });
      panel.onDidDispose(() => {
        vscode.window.showInformationMessage('custom-panel-disposed');
      });
    },
  });
  vscode.commands.registerCommand('provider.disposeText', () => textReg.dispose());
  vscode.commands.registerCommand('provider.disposeCustom', () => customReg.dispose());
  vscode.commands.registerCommand('provider.docStats', () => {
    vscode.window.showInformationMessage('doc-stats:' + openCalls + ':' + disposedCalls);
  });
};
"#;
    write_extension(
        &extensions_dir,
        "custom-editor",
        &json!({
            "name": "custom-editor",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "contributes": {
                "customEditors": [
                    {
                        "viewType": "demo.textEditor",
                        "displayName": "Demo Text",
                        "selector": [{ "filenamePattern": "*.demo" }]
                    },
                    {
                        "viewType": "demo.customEditor",
                        "displayName": "Demo Custom",
                        "selector": [{ "filenamePattern": "*.bin" }]
                    }
                ],
                "commands": [
                    { "command": "provider.disposeText", "title": "Dispose Text" },
                    { "command": "provider.disposeCustom", "title": "Dispose Custom" },
                    { "command": "provider.docStats", "title": "Doc Stats" }
                ]
            }
        }),
        "index.js",
        provider_source,
    );
    let observer_source = r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('demo.providerState', () => {
    const ext = vscode.extensions.getExtension('acme.custom-editor');
    vscode.window.showInformationMessage('provider-state:' + ext.isActive);
  });
  vscode.commands.registerCommand('demo.disposeProviders', async () => {
    await vscode.commands.executeCommand('provider.disposeText');
    await vscode.commands.executeCommand('provider.disposeCustom');
    vscode.window.showInformationMessage('providers-disposed');
  });
  vscode.commands.registerCommand('demo.stats', async () => {
    await vscode.commands.executeCommand('provider.docStats');
  });
};
"#;
    write_extension(
        &extensions_dir,
        "custom-observer",
        &json!({
            "name": "custom-observer",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": [
                "onCommand:demo.providerState",
                "onCommand:demo.disposeProviders",
                "onCommand:demo.stats"
            ],
            "contributes": {
                "commands": [
                    { "command": "demo.providerState", "title": "Provider State" },
                    { "command": "demo.disposeProviders", "title": "Dispose Providers" },
                    { "command": "demo.stats", "title": "Stats" }
                ]
            }
        }),
        "index.js",
        observer_source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);

    assert!(h.host.execute_command("demo.providerState", 201));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "provider-state:false")
    })
    .expect("custom editor provider extension should start inactive");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 201, ok: true, .. })
    });

    assert!(h.host.open_custom_editor(
        "ce-text-1",
        "demo.textEditor",
        text_file.clone(),
        "Note Title"
    ));
    h.wait_for(timeout, |e| {
        matches!(
            e,
            ExtHostEvent::Message { text, .. }
                if text == "text-resolve:plaintext:hello editor:demo.textEditor:Note Title:false"
        )
    })
    .expect("text custom editor provider should resolve with the synced document");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewUpdate { panel_id, html }
            if panel_id == "ce-text-1" && html.contains("Text hello editor"))
    })
    .expect("text custom editor should update its webview");

    assert!(h.host.execute_command("demo.providerState", 202));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "provider-state:true")
    })
    .expect("opening a custom editor should activate the contributing extension");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 202, ok: true, .. })
    });

    assert!(h.host.webview_message("ce-text-1", json!({"type": "ping", "value": 5})));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewUpdate { panel_id, html }
            if panel_id == "ce-text-1" && html.contains("Pong 5"))
    })
    .expect("custom editor webview should receive parent messages");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewPostMessage { panel_id, message }
            if panel_id == "ce-text-1" && *message == json!({"type": "pong", "value": 5}))
    })
    .expect("custom editor webview should post messages to the parent");

    assert!(h.host.dispose_webview("ce-text-1"));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "text-disposed:true")
    })
    .expect("disposing a text custom editor should cancel its token");

    assert!(h.host.open_custom_editor(
        "ce-doc-1",
        "demo.customEditor",
        doc_file.clone(),
        "Blob"
    ));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "custom-doc-open:1:undefined")
    })
    .expect("custom document should open once");
    h.wait_for(timeout, |e| {
        matches!(
            e,
            ExtHostEvent::Message { text, .. }
                if *text == format!("custom-resolve:1:{}:demo.customEditor:false", doc_file.display())
        )
    })
    .expect("custom editor should resolve with the custom document");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewUpdate { panel_id, html }
            if panel_id == "ce-doc-1" && html.contains(&format!("Custom {}", doc_file.display())))
    })
    .expect("custom editor should set its webview html");

    assert!(h.host.webview_message("ce-doc-1", json!({"type": "echo", "value": "hi"})));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewPostMessage { panel_id, message }
            if panel_id == "ce-doc-1" && *message == json!({"type": "echoed", "value": "hi"}))
    })
    .expect("custom document editor should post messages to the parent");

    assert!(h.host.open_custom_editor(
        "ce-doc-2",
        "demo.customEditor",
        doc_file.clone(),
        "Blob Two"
    ));
    h.wait_for(timeout, |e| {
        matches!(
            e,
            ExtHostEvent::Message { text, .. }
                if *text == format!("custom-resolve:1:{}:demo.customEditor:false", doc_file.display())
        )
    })
    .expect("second editor should reuse the open custom document");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::WebviewUpdate { panel_id, html }
            if panel_id == "ce-doc-2" && html.contains(&format!("Custom {}", doc_file.display())))
    })
    .expect("second custom editor should set its webview html");

    assert!(h.host.execute_command("demo.stats", 203));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "doc-stats:1:0")
    })
    .expect("custom document should still be open twice");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 203, ok: true, .. })
    });

    assert!(h.host.dispose_webview("ce-doc-1"));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "custom-panel-disposed")
    })
    .expect("disposing one custom editor panel should fire its dispose event");
    assert!(h.host.execute_command("demo.stats", 204));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "doc-stats:1:0")
    })
    .expect("custom document should remain open while another panel still uses it");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 204, ok: true, .. })
    });

    assert!(h.host.dispose_webview("ce-doc-2"));
    h.wait_for(timeout, |e| {
        matches!(
            e,
            ExtHostEvent::Message { text, .. }
                if *text == format!("custom-doc-disposed:{}:1", doc_file.display())
        )
    })
    .expect("custom document should dispose when its last editor closes");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "custom-panel-disposed")
    })
    .expect("second custom editor panel should dispose");

    assert!(h.host.execute_command("demo.stats", 205));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "doc-stats:1:1")
    })
    .expect("custom document disposal should be counted once");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 205, ok: true, .. })
    });

    assert!(h.host.execute_command("demo.disposeProviders", 206));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "providers-disposed")
    })
    .expect("provider registrations should be disposable");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 206, ok: true, .. })
    });
    assert!(h.host.open_custom_editor(
        "ce-missing",
        "demo.textEditor",
        text_file,
        "Missing"
    ));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Log { message }
            if message.contains("no custom editor provider registered for demo.textEditor"))
    })
    .expect("disposed custom editor provider should log a missing-provider error");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn debug_shim_breakpoints_sessions_and_promises() {
    let root = temp_root("debug-shim");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("main.rs"), "fn main() {}\n").unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  const started = [];
  const terminated = [];
  const changes = [];
  vscode.debug.onDidStartDebugSession(function (session) {
    started.push(
      session.name + ':' + session.type + ':' + session.id + ':' +
      session.configuration.name + ':' +
      (session.workspaceFolder ? session.workspaceFolder.uri.fsPath : 'no-folder')
    );
  });
  vscode.debug.onDidTerminateDebugSession(function (session) {
    terminated.push(session.name + ':' + session.id);
  });
  vscode.debug.onDidChangeBreakpoints(function (event) {
    changes.push(event.added.length + '/' + event.removed.length + '/' + event.changed.length);
  });

  vscode.commands.registerCommand('sample.debug', async function () {
    const root = vscode.workspace.rootPath;
    const bp = new vscode.SourceBreakpoint(
      new vscode.Location(vscode.Uri.file(root + '/main.rs'), new vscode.Range(2, 0, 2, 0)),
      true,
      'x > 1',
      '2',
      'log {x}'
    );
    vscode.window.showInformationMessage(
      'bp:' + bp.id + ':' + bp.location.range.start.line + ':' + bp.enabled + ':' +
      bp.condition + ':' + bp.hitCondition + ':' + bp.logMessage + ':' +
      (bp.location.uri.fsPath === root + '/main.rs')
    );
    const fnBp = new vscode.FunctionBreakpoint('compute', true, 'x > 2', '3');
    vscode.window.showInformationMessage(
      'fnbp:' + fnBp.id + ':' + fnBp.functionName + ':' + fnBp.enabled + ':' +
      fnBp.condition + ':' + fnBp.hitCondition + ':' +
      (fnBp instanceof vscode.FunctionBreakpoint) + ':' +
      (fnBp instanceof vscode.Breakpoint) + ':' + fnBp.logMessage
    );
    vscode.debug.addBreakpoints([bp, fnBp]);
    await new Promise(function (resolve) { setTimeout(resolve, 50); });
    const before = vscode.debug.activeDebugSession;
    const ok = await vscode.debug.startDebugging(undefined, 'Mock Debug');
    vscode.window.showInformationMessage(
      'start:' + ok + ':' + (before ? 'early' : 'none') + ':' +
      (vscode.debug.activeDebugSession ? vscode.debug.activeDebugSession.name : 'none')
    );
    await new Promise(function (resolve) { setTimeout(resolve, 20); });
    await vscode.debug.stopDebugging(vscode.debug.activeDebugSession);
    await new Promise(function (resolve) { setTimeout(resolve, 20); });
    vscode.window.showInformationMessage(
      'state:' + started.join('|') + ';' + terminated.join('|') + ';' +
      changes.join(',') + ';' + vscode.debug.breakpoints.length + ';' +
      vscode.debug.breakpoints.map(function (item) {
        return item instanceof vscode.FunctionBreakpoint
          ? 'fn:' + item.functionName + ':' + item.verified
          : 'src:' + item.location.range.start.line + ':' + item.verified;
      }).join('|') + ';' +
      (vscode.debug.activeDebugSession ? 'active' : 'inactive')
    );
    vscode.debug.removeBreakpoints([bp, fnBp]);
    await new Promise(function (resolve) { setTimeout(resolve, 20); });
    vscode.window.showInformationMessage(
      'state2:' + changes.join(',') + ';' + vscode.debug.breakpoints.length
    );
    await new Promise(function (resolve) { setTimeout(resolve, 80); });
    const serverBp = vscode.debug.breakpoints[0];
    vscode.window.showInformationMessage(
      'state3:' + changes.join(',') + ';' + vscode.debug.breakpoints.length + ';' +
      (serverBp
        ? (serverBp instanceof vscode.FunctionBreakpoint ? 'fn' : 'src') + ':' +
          serverBp.id + ':' + serverBp.functionName + ':' + serverBp.enabled + ':' +
          serverBp.condition + ':' + serverBp.hitCondition + ':' + serverBp.verified
        : 'none')
    );
    return 'done';
  });
};
"#;
    write_extension(
        &extensions_dir,
        "debug",
        &json!({
            "name": "debug-ext",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["onCommand:sample.debug"],
            "contributes": { "commands": [{ "command": "sample.debug", "title": "Debug" }] }
        }),
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    assert!(h.host.execute_command("sample.debug", 77));

    let ws_norm = workspace.canonicalize().unwrap_or_else(|_| workspace.clone());
    let bp_path = ws_norm.join("main.rs");
    let bp_id = format!("{}:2", bp_path.to_string_lossy());
    let mut current_bps: Vec<ExtDebugBreakpoint> = Vec::new();
    let mut messages: Vec<String> = Vec::new();
    let mut saw_add = false;
    let mut saw_start = false;
    let mut saw_stop = false;
    let mut saw_remove = false;
    let mut command_ok: Option<bool> = None;
    let mut state2_seen = false;
    let mut state3_seen = false;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if state2_seen && state3_seen && command_ok.is_some() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = match h.rx.recv_timeout(remaining) {
            Ok(event) => event,
            Err(_) => break,
        };
        match event {
            ExtHostEvent::Message { text, .. } => {
                if text.starts_with("state2:") {
                    state2_seen = true;
                    h.host.send(ExtHostMessage::DebugState {
                        active_session: None,
                        breakpoints: vec![ExtDebugBreakpoint {
                            id: "function:uiFn".into(),
                            path: PathBuf::new(),
                            line: 0,
                            column: None,
                            function_name: Some("uiFn".into()),
                            enabled: false,
                            verified: true,
                            condition: Some("x > 10".into()),
                            hit_condition: Some("1".into()),
                            log_message: None,
                        }],
                    });
                }
                if text.starts_with("state3:") {
                    state3_seen = true;
                }
                messages.push(text);
            }
            ExtHostEvent::DebugAddBreakpoints {
                request_id,
                breakpoints,
            } => {
                saw_add = true;
                assert_eq!(breakpoints.len(), 2, "breakpoints: {breakpoints:?}");
                let bp = &breakpoints[0];
                assert_eq!(bp.path, bp_path);
                assert_eq!(bp.line, 2);
                assert_eq!(bp.function_name, None);
                assert!(bp.enabled);
                assert_eq!(bp.condition.as_deref(), Some("x > 1"));
                assert_eq!(bp.hit_condition.as_deref(), Some("2"));
                assert_eq!(bp.log_message.as_deref(), Some("log {x}"));
                assert_eq!(bp.id, bp_id);
                let fn_bp = &breakpoints[1];
                assert_eq!(fn_bp.id, "function:compute");
                assert!(fn_bp.path.as_os_str().is_empty());
                assert_eq!(fn_bp.function_name.as_deref(), Some("compute"));
                assert!(fn_bp.enabled);
                assert_eq!(fn_bp.condition.as_deref(), Some("x > 2"));
                assert_eq!(fn_bp.hit_condition.as_deref(), Some("3"));
                assert_eq!(fn_bp.log_message, None);
                current_bps = breakpoints.clone();
                current_bps[0].verified = true;
                current_bps[1].verified = true;
                h.host.send(ExtHostMessage::AckDebug {
                    id: request_id,
                    ok: true,
                    error: None,
                    breakpoints: Some(current_bps.clone()),
                });
            }
            ExtHostEvent::DebugStart {
                request_id,
                name,
                configuration,
                folder,
            } => {
                saw_start = true;
                assert_eq!(name.as_deref(), Some("Mock Debug"));
                assert!(configuration.is_none());
                assert!(folder.is_none());
                h.host.send(ExtHostMessage::DebugState {
                    active_session: Some(ExtDebugSession {
                        id: "debug-42".into(),
                        debug_type: "mock".into(),
                        name: "Mock Debug".into(),
                        configuration: json!({ "name": "Mock Debug", "type": "mock" }),
                        workspace_folder: Some(ws_norm.clone()),
                    }),
                    breakpoints: current_bps.clone(),
                });
                h.host.send(ExtHostMessage::AckDebug {
                    id: request_id,
                    ok: true,
                    error: None,
                    breakpoints: None,
                });
            }
            ExtHostEvent::DebugStop {
                request_id,
                session_id,
            } => {
                saw_stop = true;
                assert_eq!(session_id.as_deref(), Some("debug-42"));
                h.host.send(ExtHostMessage::DebugState {
                    active_session: None,
                    breakpoints: current_bps.clone(),
                });
                h.host.send(ExtHostMessage::AckDebug {
                    id: request_id,
                    ok: true,
                    error: None,
                    breakpoints: None,
                });
            }
            ExtHostEvent::DebugRemoveBreakpoints {
                request_id,
                breakpoints,
            } => {
                saw_remove = true;
                assert_eq!(breakpoints.len(), 2);
                assert_eq!(breakpoints[0].path, bp_path);
                assert_eq!(breakpoints[0].line, 2);
                assert!(breakpoints[1].path.as_os_str().is_empty());
                assert_eq!(breakpoints[1].function_name.as_deref(), Some("compute"));
                current_bps.clear();
                h.host.send(ExtHostMessage::AckDebug {
                    id: request_id,
                    ok: true,
                    error: None,
                    breakpoints: Some(Vec::new()),
                });
            }
            ExtHostEvent::CommandResult {
                request_id,
                ok,
                error,
                ..
            } => {
                assert_eq!(request_id, 77);
                assert!(ok, "debug command failed: {error:?}");
                command_ok = Some(ok);
            }
            other => h.events.push(other),
        }
    }

    assert!(saw_add, "addBreakpoints request missing");
    assert!(saw_start, "startDebugging request missing");
    assert!(saw_stop, "stopDebugging request missing");
    assert!(saw_remove, "removeBreakpoints request missing");
    assert_eq!(command_ok, Some(true), "messages: {messages:?}");
    let find = |prefix: &str| -> String {
        messages
            .iter()
            .find(|text| text.starts_with(prefix))
            .unwrap_or_else(|| panic!("missing '{prefix}' in {messages:?}"))
            .clone()
    };
    let bp_msg = find("bp:");
    assert!(
        bp_msg.starts_with(&format!("bp:{bp_id}:2:true:x > 1:2:log {{x}}:true")),
        "bp message: {bp_msg}"
    );
    let fn_bp_msg = find("fnbp:");
    assert_eq!(
        fn_bp_msg,
        "fnbp:function:compute:compute:true:x > 2:3:true:true:undefined"
    );
    assert_eq!(find("start:"), "start:true:none:Mock Debug");
    let state_msg = find("state:");
    assert!(
        state_msg.contains(&format!(
            "Mock Debug:mock:debug-42:Mock Debug:{}",
            ws_norm.display()
        )),
        "started session missing: {state_msg}"
    );
    assert!(
        state_msg.contains("Mock Debug:debug-42"),
        "terminated session missing: {state_msg}"
    );
    assert!(
        state_msg.contains("2/0/0") && state_msg.contains("0/0/2"),
        "breakpoint add/change events missing: {state_msg}"
    );
    assert!(
        state_msg.contains(";2;") && state_msg.contains("fn:compute:true"),
        "function breakpoint missing from shim snapshot: {state_msg}"
    );
    assert!(
        state_msg.ends_with(";2;src:2:true|fn:compute:true;inactive"),
        "state tail: {state_msg}"
    );
    let state2 = find("state2:");
    assert!(state2.contains("0/2/0"), "removed event missing: {state2}");
    assert!(state2.ends_with(";0"), "state2 tail: {state2}");
    let state3 = find("state3:");
    assert!(
        state3.contains("2/0/0,0/0/2,0/2/0,1/0/0;1;fn:function:uiFn:uiFn:false:x > 10:1:true"),
        "core->shim function add event/snapshot missing: {state3}"
    );

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn shim_value_classes_and_namespaces_are_available() {
    let root = temp_root("value-types");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  const ci = new vscode.CompletionItem('foo', vscode.CompletionItemKind.Function);
  ci.detail = 'fn';
  const list = new vscode.CompletionList([ci], true);
  const hover = new vscode.Hover(new vscode.MarkdownString('**hi**'), new vscode.Range(0, 0, 0, 1));
  const snippet = new vscode.SnippetString().appendText('x').appendTabstop(1);
  const sym = new vscode.DocumentSymbol('Foo', 'class', vscode.SymbolKind.Class, new vscode.Range(0, 0, 2, 0), new vscode.Range(0, 0, 0, 3));
  const action = new vscode.CodeAction('Fix', vscode.CodeActionKind.QuickFix.append('test'));
  const icon = new vscode.ThemeIcon('zap', new vscode.ThemeColor('charts.red'));
  const rel = new vscode.RelativePattern(vscode.Uri.file('/tmp'), '**/*.rs');
  const cmd = new vscode.Command('Run', 'sample.run', 1);
  const err = vscode.FileSystemError.FileNotFound('nope');
  vscode.window.showInformationMessage([
    vscode.version,
    list.items.length,
    list.isIncomplete,
    hover.contents.length,
    snippet.value,
    sym.kind,
    action.kind.value,
    vscode.CodeActionKind.QuickFix.contains(action.kind),
    icon.id,
    icon.color.id,
    rel.pattern,
    cmd.command,
    err.code,
    vscode.TaskScope.Workspace,
    typeof vscode.DocumentSymbol,
    typeof vscode.CompletionItemKind,
  ].join('|'));
  return {};
};
"#;

    write_extension(
        &extensions_dir,
        "values",
        &json!({
            "name": "values-ext",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onStartupFinished"]
        }),
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    let message = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("1.151.0|"))
        })
        .expect("activation should report constructed classes");
    match message {
        ExtHostEvent::Message { text, .. } => {
            assert_eq!(
                text,
                "1.151.0|1|true|1|x$1|4|quickfix.test|true|zap|charts.red|**/*.rs|sample.run|FileNotFound|2|function|object"
            );
        }
        _ => unreachable!(),
    }
    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn shim_exposes_testing_type_hierarchy_telemetry_and_terminal_shell_apis() {
    let root = temp_root("shim-testing-api");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  vscode.commands.registerCommand('shim.api', function () {
    const disposables = [];
    disposables.push(vscode.languages.registerTypeHierarchyProvider('*', {
      prepareTypeHierarchy: () => [],
      provideTypeHierarchySupertypes: () => [],
      provideTypeHierarchySubtypes: () => []
    }));
    const th = new vscode.TypeHierarchyItem(
      vscode.SymbolKind.Class,
      'Thing',
      'detail',
      vscode.Uri.file('/tmp/thing.ts'),
      new vscode.Range(0, 0, 0, 1),
      new vscode.Range(0, 0, 0, 4)
    );
    const trusted = new vscode.TelemetryTrustedValue('secret');
    const telemetryEvents = [];
    const logger = vscode.env.createTelemetryLogger({
      sendEventData: function (name) { telemetryEvents.push(name); },
      sendErrorData: function (name) { telemetryEvents.push('err:' + name); }
    });
    const hasTelemetryStateEvent = typeof logger.onDidChangeEnableStates === 'function';
    logger.logUsage('evt', { a: 1 });
    logger.logError('bad', { b: 2 });
    disposables.push(logger);

    disposables.push(vscode.window.onDidStartTerminalShellExecution(function () {}));
    disposables.push(vscode.window.onDidEndTerminalShellExecution(function () {}));
    disposables.push(vscode.window.onDidChangeTerminalShellIntegration(function () {}));
    disposables.push(vscode.window.registerTerminalLinkProvider({
      handleTerminalLink: function () { return undefined; }
    }));
    const notebookEvents = [
      vscode.workspace.onDidOpenNotebookDocument,
      vscode.workspace.onDidChangeNotebookDocument,
      vscode.workspace.onDidSaveNotebookDocument,
      vscode.workspace.onDidCloseNotebookDocument
    ].every(function (fn) { return typeof fn === 'function'; });

    const controller = vscode.tests.createTestController('test-id', 'Test Label');
    controller.resolveHandler = function () {};
    controller.refreshHandler = function () {};
    const profile = controller.createRunProfile(
      'Run',
      vscode.TestRunProfileKind.Run,
      function () {},
      true,
      vscode.TestTag.make('tag'),
      false
    );
    const item = controller.createTestItem('root', 'Root', vscode.Uri.file('/tmp/root.ts'));
    const child = controller.createTestItem('child', 'Child');
    item.children.add(child);
    controller.items.add(item);
    const request = new vscode.TestRunRequest([item], undefined, profile, false);
    const run = controller.createTestRun(request, 'Run name', true);
    run.appendOutput('hello');
    run.appendOutputWithLocation('!', new vscode.Position(0, 0), child);
    const message = vscode.TestMessage.diff('mismatch', 'want', 'got');
    run.failed(child, message, 5);
    run.end();
    const coverage = new vscode.FileCoverage(
      vscode.Uri.file('/tmp/a.ts'),
      new vscode.TestCoverageCount(2, 3),
      new vscode.TestCoverageCount(1, 2)
    );
    const statement = new vscode.StatementCoverage(
      true,
      new vscode.Position(0, 0),
      [new vscode.BranchCoverage(true, new vscode.Position(0, 0), 'if')]
    );
    const decl = new vscode.DeclarationCoverage('f', true, new vscode.Position(0, 0));
    const summary = {
      typeHierarchy: typeof vscode.TypeHierarchyItem === 'function' && th.name === 'Thing' &&
        th.kind === vscode.SymbolKind.Class && th.selectionRange.end.character === 4 &&
        typeof disposables[0].dispose === 'function',
      trusted: trusted.value,
      telemetry: hasTelemetryStateEvent && telemetryEvents.join(','),
      terminal: disposables.slice(1).every(function (d) { return typeof d.dispose === 'function'; }),
      notebooks: Array.isArray(vscode.workspace.notebookDocuments) &&
        vscode.workspace.notebookDocuments.length === 0 && notebookEvents,
      controller: vscode.tests.createTestController('extra', 'Extra').id,
      items: controller.items.size + ':' + item.children.size + ':' +
        (item.children.get('child') === child) + ':' +
        (typeof controller.resolveHandler === 'function') + ':' +
        (typeof controller.refreshHandler === 'function'),
      profile: profile.label + ':' + profile.kind + ':' + profile.isDefault,
      kinds: [vscode.TestRunProfileKind.Run, vscode.TestRunProfileKind.Debug,
        vscode.TestRunProfileKind.Coverage].join(','),
      run: run.output + ':' + run.isPersisted + ':' + request.include.length + ':' +
        message.expectedOutput + ':' + message.actualOutput,
      coverage: coverage.statementCoverage.covered + '/' +
        coverage.statementCoverage.total + ':' + statement.branches[0].label + ':' + decl.name,
      tag: vscode.TestTag.make('t').id
    };
    for (const disposable of disposables) disposable.dispose();
    return JSON.stringify(summary);
  });
  return {};
};
"#;

    write_extension(
        &extensions_dir,
        "testing-api",
        &json!({
            "name": "testing-api",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:shim.api"],
            "contributes": {
                "commands": [{ "command": "shim.api", "title": "Shim API" }]
            }
        }),
        "extension.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    assert!(h.host.execute_command("shim.api", 42));
    let result = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::CommandResult { request_id: 42, .. }))
        .expect("shim.api result");
    let value = match result {
        ExtHostEvent::CommandResult { ok, error, result, .. } => {
            assert!(ok, "shim.api failed: {error:?}");
            result.expect("shim.api should return a JSON summary")
        }
        other => unreachable!("unexpected: {other:?}"),
    };
    let json_text = value
        .as_str()
        .unwrap_or_else(|| panic!("command result should be JSON text: {value}"));
    let summary: Value = serde_json::from_str(json_text).expect("summary should be JSON");
    assert_eq!(summary["typeHierarchy"], json!(true));
    assert_eq!(summary["trusted"], json!("secret"));
    assert_eq!(summary["telemetry"], json!("evt,err:bad"));
    assert_eq!(summary["terminal"], json!(true));
    assert_eq!(summary["notebooks"], json!(true));
    assert_eq!(summary["controller"], json!("extra"));
    assert_eq!(summary["items"], json!("1:1:true:true:true"));
    assert_eq!(summary["profile"], json!("Run:1:true"));
    assert_eq!(summary["kinds"], json!("1,2,3"));
    assert_eq!(summary["run"], json!("hello!:true:1:want:got"));
    assert_eq!(summary["coverage"], json!("2/3:if:f"));
    assert_eq!(summary["tag"], json!("t"));

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn language_providers_are_bridged_and_normalized() {
    let root = temp_root("language-providers");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  const selector = { language: 'langtest', scheme: 'file' };

  vscode.languages.registerCompletionItemProvider(selector, {
    provideCompletionItem(document, position, token, context) {
      const item = new vscode.CompletionItem('hello', vscode.CompletionItemKind.Function);
      item.detail = 'greeting';
      item.documentation = new vscode.MarkdownString('**doc**');
      item.insertText = 'hello()';
      return new vscode.CompletionList([item], true);
    }
  }, '.');

  vscode.languages.registerHoverProvider(selector, {
    provideHover(document, position) {
      return new vscode.Hover(new vscode.MarkdownString('**hover**'));
    }
  });

  vscode.languages.registerDefinitionProvider(selector, {
    provideDefinition(document, position) {
      return new vscode.Location(vscode.Uri.file('/tmp/def.rs'), new vscode.Range(1, 2, 1, 5));
    }
  });

  vscode.languages.registerReferenceProvider(selector, {
    provideReferences(document, position, context) {
      return [
        new vscode.Location(vscode.Uri.file('/tmp/a.rs'), new vscode.Range(0, 0, 0, 1)),
        new vscode.Location(vscode.Uri.file('/tmp/b.rs'), new vscode.Position(3, 4)),
      ];
    }
  });

  vscode.languages.registerDocumentSymbolProvider(selector, {
    provideDocumentSymbols(document) {
      return [new vscode.DocumentSymbol(
        'Thing',
        'struct',
        vscode.SymbolKind.Struct,
        new vscode.Range(0, 0, 2, 0),
        new vscode.Range(0, 4, 0, 9)
      )];
    }
  });

  vscode.languages.registerDocumentFormattingEditProvider(selector, {
    provideDocumentFormattingEdits(document, options) {
      return [vscode.TextEdit.replace(new vscode.Range(0, 0, 0, 3), 'formatted:' + options.tabSize)];
    }
  });

  vscode.languages.registerDocumentRangeFormattingEditProvider(selector, {
    provideDocumentRangeFormattingEdits(document, range, options) {
      return [vscode.TextEdit.replace(range, 'R')];
    }
  });

  vscode.languages.registerCodeActionsProvider(selector, {
    provideCodeActions(document, range, context) {
      const action = new vscode.CodeAction('Fix thing', vscode.CodeActionKind.QuickFix);
      action.isPreferred = true;
      const edit = new vscode.WorkspaceEdit();
      edit.replace(vscode.Uri.file(document.fileName), new vscode.Range(0, 0, 0, 1), 'F');
      action.edit = edit;
      const cmd = new vscode.CodeAction('Run command');
      cmd.command = new vscode.Command('Run', 'sample.run', 3);
      return [action, cmd];
    }
  });

  vscode.languages.registerRenameProvider(selector, {
    provideRenameEdits(document, position, newName) {
      const edit = new vscode.WorkspaceEdit();
      edit.replace(
        vscode.Uri.file(document.fileName),
        new vscode.Range(position.line, position.character, position.line, position.character + 1),
        newName
      );
      return edit;
    }
  });

  // Selectors that do not match the test document must be ignored.
  vscode.languages.registerHoverProvider('mismatch', {
    provideHover() {
      return new vscode.Hover('wrong');
    }
  });
  vscode.languages.registerDocumentSymbolProvider({ language: 'other' }, {
    provideDocumentSymbols() {
      return [];
    }
  });
  return {};
};
"#;

    write_extension(
        &extensions_dir,
        "languages",
        &json!({
            "name": "languages-ext",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onStartupFinished"]
        }),
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    let doc_path = workspace.join("doc.langtest");
    let doc_uri = format!("file://{}", doc_path.display());
    assert!(h
        .host
        .did_open(&doc_path, "langtest", "hello world\nsecond line\n", 1));
    let other_path = workspace.join("other.other");
    assert!(h.host.did_open(&other_path, "other", "x", 1));

    // Completion: CompletionList is unwrapped, kind converted to 1-based LSP.
    assert!(h.host.request_language(
        1,
        "completion",
        &doc_path,
        "langtest",
        0,
        2,
        None,
        json!({ "triggerKind": 1, "triggerCharacter": "." }),
    ));
    let (kind, matched, ok, result, error) = wait_language_response(&mut h, 1, timeout);
    assert_eq!(kind, "completion");
    assert!(matched, "completion provider should match");
    assert!(ok, "completion failed: {error:?}");
    assert_eq!(result["isIncomplete"], json!(true));
    let items = result["items"].as_array().expect("completion items array");
    assert_eq!(items.len(), 1, "items: {items:?}");
    assert_eq!(items[0]["label"], json!("hello"));
    assert_eq!(items[0]["kind"], json!(3)); // CompletionItemKind.Function = 2 -> LSP 3
    assert_eq!(items[0]["detail"], json!("greeting"));
    assert_eq!(items[0]["documentation"], json!("**doc**"));
    assert_eq!(items[0]["insertText"], json!("hello()"));

    // Hover.
    assert!(h
        .host
        .request_language(2, "hover", &doc_path, "langtest", 0, 1, None, json!({})));
    let (kind, matched, ok, result, error) = wait_language_response(&mut h, 2, timeout);
    assert_eq!(kind, "hover");
    assert!(matched);
    assert!(ok, "hover failed: {error:?}");
    assert_eq!(result["contents"]["kind"], json!("markdown"));
    assert_eq!(result["contents"]["value"], json!("**hover**"));

    // Definition.
    assert!(h
        .host
        .request_language(3, "definition", &doc_path, "langtest", 0, 1, None, json!({})));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 3, timeout);
    assert!(matched);
    assert!(ok, "definition failed: {error:?}");
    assert_eq!(
        result,
        json!([{
            "uri": "file:///tmp/def.rs",
            "range": {
                "start": { "line": 1, "character": 2 },
                "end": { "line": 1, "character": 5 }
            }
        }])
    );

    // References, including a zero-width range from a bare Position.
    assert!(h
        .host
        .request_language(4, "references", &doc_path, "langtest", 0, 1, None, json!({})));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 4, timeout);
    assert!(matched);
    assert!(ok, "references failed: {error:?}");
    let refs = result.as_array().expect("references array");
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0]["uri"], json!("file:///tmp/a.rs"));
    assert_eq!(refs[1]["uri"], json!("file:///tmp/b.rs"));
    assert_eq!(
        refs[1]["range"],
        json!({
            "start": { "line": 3, "character": 4 },
            "end": { "line": 3, "character": 4 }
        })
    );

    // Document symbols: SymbolKind.Struct is 22 in VS Code, 23 in LSP.
    assert!(h.host.request_language(
        5,
        "documentSymbol",
        &doc_path,
        "langtest",
        0,
        0,
        None,
        json!({}),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 5, timeout);
    assert!(matched);
    assert!(ok, "documentSymbol failed: {error:?}");
    assert_eq!(
        result,
        json!([{
            "name": "Thing",
            "detail": "struct",
            "kind": 23,
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 2, "character": 0 }
            },
            "selectionRange": {
                "start": { "line": 0, "character": 4 },
                "end": { "line": 0, "character": 9 }
            }
        }])
    );

    // Formatting passes options and returns TextEdit[].
    assert!(h.host.request_language(
        6,
        "formatting",
        &doc_path,
        "langtest",
        0,
        0,
        None,
        json!({ "options": { "tabSize": 2, "insertSpaces": true } }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 6, timeout);
    assert!(matched);
    assert!(ok, "formatting failed: {error:?}");
    assert_eq!(
        result,
        json!([{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 3 }
            },
            "newText": "formatted:2"
        }])
    );

    // Range formatting receives the requested end position.
    assert!(h.host.request_language(
        7,
        "rangeFormatting",
        &doc_path,
        "langtest",
        0,
        1,
        Some((1, 5)),
        json!({ "options": { "tabSize": 4, "insertSpaces": true } }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 7, timeout);
    assert!(matched);
    assert!(ok, "rangeFormatting failed: {error:?}");
    assert_eq!(
        result,
        json!([{
            "range": {
                "start": { "line": 0, "character": 1 },
                "end": { "line": 1, "character": 5 }
            },
            "newText": "R"
        }])
    );

    // Code actions: one with a workspace edit, one with a command.
    assert!(h.host.request_language(
        8,
        "codeAction",
        &doc_path,
        "langtest",
        0,
        0,
        Some((0, 5)),
        json!({ "diagnostics": [], "triggerKind": 1 }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 8, timeout);
    assert!(matched);
    assert!(ok, "codeAction failed: {error:?}");
    let actions = result.as_array().expect("actions array");
    assert_eq!(actions.len(), 2, "actions: {actions:?}");
    assert_eq!(actions[0]["title"], json!("Fix thing"));
    assert_eq!(actions[0]["kind"], json!("quickfix"));
    assert_eq!(actions[0]["isPreferred"], json!(true));
    assert_eq!(
        actions[0]["edit"]["changes"][&doc_uri],
        json!([{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            },
            "newText": "F"
        }])
    );
    assert_eq!(actions[1]["title"], json!("Run command"));
    assert_eq!(
        actions[1]["command"],
        json!({ "command": "sample.run", "arguments": [3] })
    );

    // Rename returns a WorkspaceEdit normalized to LSP `changes`.
    assert!(h.host.request_language(
        9,
        "rename",
        &doc_path,
        "langtest",
        0,
        1,
        None,
        json!({ "newName": "renamed" }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 9, timeout);
    assert!(matched);
    assert!(ok, "rename failed: {error:?}");
    assert_eq!(
        result["changes"][&doc_uri],
        json!([{
            "range": {
                "start": { "line": 0, "character": 1 },
                "end": { "line": 0, "character": 2 }
            },
            "newText": "renamed"
        }])
    );

    // No provider matches the other document's language.
    assert!(h
        .host
        .request_language(10, "hover", &other_path, "other", 0, 0, None, json!({})));
    let (kind, matched, ok, result, _) = wait_language_response(&mut h, 10, timeout);
    assert_eq!(kind, "hover");
    assert!(!matched, "hover provider should not match language 'other'");
    assert!(ok);
    assert_eq!(result, Value::Null);

    // The documentSymbol provider registered for 'other' does match and
    // returns an empty list.
    assert!(h.host.request_language(
        11,
        "documentSymbol",
        &other_path,
        "other",
        0,
        0,
        None,
        json!({}),
    ));
    let (_, matched, ok, result, _) = wait_language_response(&mut h, 11, timeout);
    assert!(matched);
    assert!(ok);
    assert_eq!(result, json!([]));

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn extended_language_providers_are_bridged_and_normalized() {
    let root = temp_root("language-providers-extra");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  const selector = { language: 'langtest', scheme: 'file' };

  vscode.languages.registerDocumentHighlightProvider(selector, {
    provideDocumentHighlights(document, position) {
      return [
        new vscode.DocumentHighlight(new vscode.Range(0, 0, 0, 5), vscode.DocumentHighlightKind.Write),
        new vscode.DocumentHighlight(new vscode.Range(1, 0, 1, 2), vscode.DocumentHighlightKind.Read)
      ];
    }
  });

  vscode.languages.registerSignatureHelpProvider(selector, {
    provideSignatureHelp(document, position, token, context) {
      const sig = new vscode.SignatureInformation('fn(a, b)', new vscode.MarkdownString('sig **doc**'));
      sig.parameters = [
        new vscode.ParameterInformation('a', 'first'),
        new vscode.ParameterInformation([5, 6], new vscode.MarkdownString('second'))
      ];
      const help = new vscode.SignatureHelp();
      help.signatures = [sig];
      help.activeSignature = 0;
      help.activeParameter = context.triggerCharacter === ',' ? 1 : 0;
      return help;
    }
  }, '(', ',');

  vscode.languages.registerInlayHintsProvider(selector, {
    provideInlayHints(document, range) {
      const hint = new vscode.InlayHint(
        new vscode.Position(0, 5),
        [new vscode.InlayHintLabelPart(': '), new vscode.InlayHintLabelPart('string')],
        vscode.InlayHintKind.Type
      );
      hint.tooltip = new vscode.MarkdownString('hint tip');
      hint.paddingLeft = true;
      return [hint];
    }
  });

  vscode.languages.registerCodeLensProvider(selector, {
    provideCodeLenses(document) {
      const resolved = new vscode.CodeLens(
        new vscode.Range(0, 0, 0, 5),
        new vscode.Command('Run', 'sample.run', 7)
      );
      const pending = new vscode.CodeLens(new vscode.Range(1, 0, 1, 3));
      return [resolved, pending];
    },
    resolveCodeLens(lens) {
      lens.command = new vscode.Command('Resolved', 'sample.resolved');
      return lens;
    }
  });

  vscode.languages.registerDocumentLinkProvider(selector, {
    provideDocumentLinks(document) {
      const withTarget = new vscode.DocumentLink(
        new vscode.Range(0, 0, 0, 2),
        vscode.Uri.file('/tmp/link.rs')
      );
      withTarget.tooltip = 'open link';
      const unresolved = new vscode.DocumentLink(new vscode.Range(0, 2, 0, 4));
      return [withTarget, unresolved];
    },
    resolveDocumentLink(link) {
      link.target = vscode.Uri.file('/tmp/resolved.rs');
      return link;
    }
  });

  vscode.languages.registerFoldingRangeProvider(selector, {
    provideFoldingRanges(document) {
      return [
        new vscode.FoldingRange(0, 2, vscode.FoldingRangeKind.Region),
        new vscode.FoldingRange(3, 5)
      ];
    }
  });

  vscode.languages.registerSelectionRangeProvider(selector, {
    provideSelectionRanges(document, positions) {
      return positions.map((pos) => {
        const inner = new vscode.SelectionRange(new vscode.Range(pos.line, 0, pos.line, 4));
        return new vscode.SelectionRange(new vscode.Range(0, 0, 2, 0), inner);
      });
    }
  });

  vscode.languages.registerOnTypeFormattingEditProvider(selector, {
    provideOnTypeFormattingEdits(document, position, ch, options) {
      return [
        vscode.TextEdit.replace(
          new vscode.Range(position.line, 0, position.line, 1),
          'on:' + ch + ':' + options.tabSize
        )
      ];
    }
  }, '}', ';');

  vscode.languages.registerWorkspaceSymbolProvider({
    provideWorkspaceSymbols(query) {
      return [
        new vscode.SymbolInformation(
          'Sym' + query,
          vscode.SymbolKind.Function,
          'mod',
          new vscode.Location(vscode.Uri.file('/tmp/w.rs'), new vscode.Range(1, 0, 1, 4))
        )
      ];
    }
  });

  vscode.languages.registerCallHierarchyProvider(selector, {
    prepareCallHierarchy(document, position) {
      return new vscode.CallHierarchyItem(
        vscode.SymbolKind.Method,
        'callee',
        'Callee detail',
        vscode.Uri.file('/tmp/call.rs'),
        new vscode.Range(0, 0, 2, 0),
        new vscode.Range(0, 4, 0, 10)
      );
    }
  });

  vscode.languages.registerDocumentSemanticTokensProvider(selector, {
    provideDocumentSemanticTokens() {
      const legend = new vscode.SemanticTokensLegend(['function', 'variable'], ['declaration']);
      const builder = new vscode.SemanticTokensBuilder(legend);
      builder.push(0, 0, 5, 'function', ['declaration']);
      builder.push(0, 6, 1, 'variable', []);
      return builder.build('rid-1');
    }
  }, new vscode.SemanticTokensLegend(['function', 'variable'], ['declaration']));

  vscode.languages.registerDocumentRangeSemanticTokensProvider(selector, {
    provideDocumentRangeSemanticTokens() {
      return new vscode.SemanticTokens(Uint32Array.from([1, 2, 3, 0, 0]), 'rid-2');
    }
  }, new vscode.SemanticTokensLegend(['function'], []));

  vscode.languages.registerColorProvider(selector, {
    provideDocumentColors() {
      return [
        new vscode.ColorInformation(
          new vscode.Range(0, 0, 0, 4),
          new vscode.Color(1, 0.5, 0, 1)
        )
      ];
    },
    provideColorPresentations(color, context) {
      const presentation = new vscode.ColorPresentation(
        'rgb(' + color.red + ',' + color.green + ',' + color.blue + ',' + color.alpha + ')'
      );
      presentation.textEdit = vscode.TextEdit.replace(context.range, 'red');
      return [presentation];
    }
  });

  vscode.languages.registerLinkedEditingRangeProvider(selector, {
    provideLinkedEditingRanges() {
      return new vscode.LinkedEditingRanges(
        [new vscode.Range(0, 0, 0, 1), new vscode.Range(0, 2, 0, 3)],
        /[a-z]+/
      );
    }
  });

  vscode.languages.registerFoldingRangeProvider('other', {
    provideFoldingRanges() {
      return [new vscode.FoldingRange(0, 9)];
    }
  });

  vscode.languages.registerDocumentHighlightProvider('errdoc', {
    provideDocumentHighlights() {
      throw new Error('boom');
    }
  });
  return {};
};
"#;

    write_extension(
        &extensions_dir,
        "languages-extra",
        &json!({
            "name": "languages-extra",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onStartupFinished"]
        }),
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    let doc_path = workspace.join("doc.langtest");
    let doc_uri = format!("file://{}", doc_path.display());
    assert!(h
        .host
        .did_open(&doc_path, "langtest", "hello world\nsecond line\nthird\nfourth\nfifth\nsixth\n", 1));
    let err_path = workspace.join("err.errdoc");
    assert!(h.host.did_open(&err_path, "errdoc", "x", 1));

    // Document highlights: kind converted from 0-based VS Code to 1-based LSP.
    assert!(h.host.request_language(
        1,
        "documentHighlight",
        &doc_path,
        "langtest",
        0,
        1,
        None,
        json!({}),
    ));
    let (kind, matched, ok, result, error) = wait_language_response(&mut h, 1, timeout);
    assert_eq!(kind, "documentHighlight");
    assert!(matched);
    assert!(ok, "documentHighlight failed: {error:?}");
    assert_eq!(
        result,
        json!([
            {
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 5 }
                },
                "kind": 3
            },
            {
                "range": {
                    "start": { "line": 1, "character": 0 },
                    "end": { "line": 1, "character": 2 }
                },
                "kind": 2
            }
        ])
    );

    // Signature help with trigger context and parameter labels (string/tuple).
    assert!(h.host.request_language(
        2,
        "signatureHelp",
        &doc_path,
        "langtest",
        0,
        1,
        None,
        json!({ "triggerKind": 2, "triggerCharacter": "," }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 2, timeout);
    assert!(matched);
    assert!(ok, "signatureHelp failed: {error:?}");
    assert_eq!(result["activeSignature"], json!(0));
    assert_eq!(result["activeParameter"], json!(1));
    assert_eq!(result["signatures"][0]["label"], json!("fn(a, b)"));
    assert_eq!(result["signatures"][0]["documentation"], json!("sig **doc**"));
    assert_eq!(
        result["signatures"][0]["parameters"][0],
        json!({ "label": "a", "documentation": "first" })
    );
    assert_eq!(
        result["signatures"][0]["parameters"][1],
        json!({ "label": [5, 6], "documentation": "second" })
    );

    // Inlay hints join label parts; tooltip/padding/kind preserved.
    assert!(h
        .host
        .request_language(3, "inlayHints", &doc_path, "langtest", 0, 0, Some((6, 0)), json!({})));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 3, timeout);
    assert!(matched);
    assert!(ok, "inlayHints failed: {error:?}");
    assert_eq!(
        result,
        json!([{
            "position": { "line": 0, "character": 5 },
            "label": ": string",
            "kind": 1,
            "tooltip": "hint tip",
            "paddingLeft": true
        }])
    );

    // Code lens computes and resolves lazy lenses.
    assert!(h
        .host
        .request_language(4, "codeLens", &doc_path, "langtest", 0, 0, None, json!({})));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 4, timeout);
    assert!(matched);
    assert!(ok, "codeLens failed: {error:?}");
    assert_eq!(result.as_array().map(Vec::len), Some(2));
    assert_eq!(
        result[0],
        json!({
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 5 }
            },
            "command": { "title": "Run", "command": "sample.run", "arguments": [7] }
        })
    );
    assert_eq!(result[1]["command"]["command"], json!("sample.resolved"));
    assert_eq!(result[1]["command"]["title"], json!("Resolved"));

    // Document links resolve target URIs lazily.
    assert!(h
        .host
        .request_language(5, "documentLink", &doc_path, "langtest", 0, 0, None, json!({})));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 5, timeout);
    assert!(matched);
    assert!(ok, "documentLink failed: {error:?}");
    assert_eq!(
        result[0],
        json!({
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 2 }
            },
            "target": "file:///tmp/link.rs",
            "tooltip": "open link"
        })
    );
    assert_eq!(result[1]["target"], json!("file:///tmp/resolved.rs"));

    // Folding ranges normalize kind names and ignore mismatched selectors.
    assert!(h
        .host
        .request_language(6, "foldingRange", &doc_path, "langtest", 0, 0, None, json!({})));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 6, timeout);
    assert!(matched);
    assert!(ok, "foldingRange failed: {error:?}");
    assert_eq!(
        result,
        json!([
            { "startLine": 0, "endLine": 2, "kind": "region" },
            { "startLine": 3, "endLine": 5 }
        ])
    );

    // Selection ranges preserve the nested parent chain.
    assert!(h.host.request_language(
        7,
        "selectionRange",
        &doc_path,
        "langtest",
        1,
        2,
        None,
        json!({ "positions": [{ "line": 1, "character": 2 }] }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 7, timeout);
    assert!(matched);
    assert!(ok, "selectionRange failed: {error:?}");
    assert_eq!(result[0]["range"]["start"], json!({ "line": 0, "character": 0 }));
    assert_eq!(result[0]["parent"]["range"]["start"], json!({ "line": 1, "character": 0 }));
    assert_eq!(result[0]["parent"]["range"]["end"], json!({ "line": 1, "character": 4 }));

    // On-type formatting receives the trigger character and options.
    assert!(h.host.request_language(
        8,
        "onTypeFormatting",
        &doc_path,
        "langtest",
        1,
        3,
        None,
        json!({ "triggerCharacter": "}", "options": { "tabSize": 2, "insertSpaces": true } }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 8, timeout);
    assert!(matched);
    assert!(ok, "onTypeFormatting failed: {error:?}");
    assert_eq!(
        result,
        json!([{
            "range": {
                "start": { "line": 1, "character": 0 },
                "end": { "line": 1, "character": 1 }
            },
            "newText": "on:}:2"
        }])
    );

    // Workspace symbols: single-provider registration defaults to selector '*'.
    assert!(h.host.request_language(
        9,
        "workspaceSymbol",
        Path::new(""),
        "langtest",
        0,
        0,
        None,
        json!({ "query": "Query" }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 9, timeout);
    assert!(matched);
    assert!(ok, "workspaceSymbol failed: {error:?}");
    assert_eq!(
        result[0],
        json!({
            "name": "SymQuery",
            "kind": 12,
            "containerName": "mod",
            "location": {
                "uri": "file:///tmp/w.rs",
                "range": {
                    "start": { "line": 1, "character": 0 },
                    "end": { "line": 1, "character": 4 }
                }
            }
        })
    );

    // Call hierarchy prepare.
    assert!(h.host.request_language(
        10,
        "callHierarchy",
        &doc_path,
        "langtest",
        0,
        4,
        None,
        json!({}),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 10, timeout);
    assert!(matched);
    assert!(ok, "callHierarchy failed: {error:?}");
    assert_eq!(
        result[0],
        json!({
            "name": "callee",
            "kind": 6,
            "detail": "Callee detail",
            "uri": "file:///tmp/call.rs",
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 2, "character": 0 }
            },
            "selectionRange": {
                "start": { "line": 0, "character": 4 },
                "end": { "line": 0, "character": 10 }
            }
        })
    );

    // Semantic tokens encode deltas and carry legend/resultId.
    assert!(h.host.request_language(
        11,
        "documentSemanticTokens",
        &doc_path,
        "langtest",
        0,
        0,
        None,
        json!({}),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 11, timeout);
    assert!(matched);
    assert!(ok, "semantic tokens failed: {error:?}");
    assert_eq!(result["data"], json!([0, 0, 5, 0, 1, 0, 6, 1, 1, 0]));
    assert_eq!(result["resultId"], json!("rid-1"));
    assert_eq!(
        result["legend"],
        json!({ "tokenTypes": ["function", "variable"], "tokenModifiers": ["declaration"] })
    );
    assert!(h.host.request_language(
        12,
        "documentRangeSemanticTokens",
        &doc_path,
        "langtest",
        0,
        0,
        Some((1, 0)),
        json!({}),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 12, timeout);
    assert!(matched);
    assert!(ok, "range semantic tokens failed: {error:?}");
    assert_eq!(result["data"], json!([1, 2, 3, 0, 0]));
    assert_eq!(result["resultId"], json!("rid-2"));

    // Document colors and color presentations share one registration.
    assert!(h
        .host
        .request_language(13, "documentColor", &doc_path, "langtest", 0, 0, None, json!({})));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 13, timeout);
    assert!(matched);
    assert!(ok, "documentColor failed: {error:?}");
    assert_eq!(
        result[0],
        json!({
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 4 }
            },
            "color": { "red": 1, "green": 0.5, "blue": 0, "alpha": 1 }
        })
    );
    assert!(h.host.request_language(
        14,
        "colorPresentation",
        &doc_path,
        "langtest",
        0,
        0,
        Some((0, 4)),
        json!({
            "color": { "red": 1, "green": 0.5, "blue": 0, "alpha": 1 },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 4 }
            }
        }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 14, timeout);
    assert!(matched);
    assert!(ok, "colorPresentation failed: {error:?}");
    assert_eq!(result[0]["label"], json!("rgb(1,0.5,0,1)"));
    assert_eq!(result[0]["textEdit"]["newText"], json!("red"));

    // Linked editing ranges include the word pattern source.
    assert!(h.host.request_language(
        15,
        "linkedEditingRange",
        &doc_path,
        "langtest",
        0,
        0,
        None,
        json!({}),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 15, timeout);
    assert!(matched);
    assert!(ok, "linkedEditingRange failed: {error:?}");
    assert_eq!(result["wordPattern"], json!("[a-z]+"));
    assert_eq!(result["ranges"].as_array().map(Vec::len), Some(2));

    // Provider errors are reported when every matching provider fails.
    assert!(h.host.request_language(
        16,
        "documentHighlight",
        &err_path,
        "errdoc",
        0,
        0,
        None,
        json!({}),
    ));
    let (kind, matched, ok, result, error) = wait_language_response(&mut h, 16, timeout);
    assert_eq!(kind, "documentHighlight");
    assert!(matched);
    assert!(!ok);
    assert_eq!(error.as_deref(), Some("boom"));
    assert_eq!(result, Value::Null);

    let _ = doc_uri;
    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}
#[test]
fn file_system_watchers_match_paths_and_emit_events() {
    let root = temp_root("file-watchers");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

let txtWatcher;
let ignoredWatcher;

exports.activate = function () {
  txtWatcher = vscode.workspace.createFileSystemWatcher(
    new vscode.RelativePattern(vscode.Uri.file(vscode.workspace.rootPath), '**/*.txt')
  );
  txtWatcher.onDidCreate((uri) => vscode.window.showInformationMessage('txt-create:' + uri.fsPath));
  txtWatcher.onDidChange((uri) => vscode.window.showInformationMessage('txt-change:' + uri.fsPath));
  txtWatcher.onDidDelete((uri) => vscode.window.showInformationMessage('txt-delete:' + uri.fsPath));

  ignoredWatcher = vscode.workspace.createFileSystemWatcher('ignored/**', true, false, false);
  ignoredWatcher.onDidCreate((uri) => vscode.window.showInformationMessage('ignored-create:' + uri.fsPath));
  ignoredWatcher.onDidChange((uri) => vscode.window.showInformationMessage('ignored-change:' + uri.fsPath));

  vscode.commands.registerCommand('sample.disposeWatcher', () => {
    txtWatcher.dispose();
    ignoredWatcher.dispose();
  });
};
"#;
    write_extension(
        &extensions_dir,
        "watcher",
        &json!({
            "name": "watcher",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["*"],
            "contributes": { "commands": [{ "command": "sample.disposeWatcher", "title": "Dispose" }] }
        }),
        "index.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    // Wait for eager activation to register the watchers.
    assert!(h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Log { message } if message.contains("[acme.watcher] activated"))
    }).is_some());

    let txt = workspace.join("notes").join("a.txt");
    assert!(h.host.file_system_event("create", &txt));
    assert_eq!(
        wait_info_message(&mut h, timeout, "txt-create:"),
        format!("txt-create:{}", txt.display())
    );
    assert!(h.host.file_system_event("change", &txt));
    assert_eq!(
        wait_info_message(&mut h, timeout, "txt-change:"),
        format!("txt-change:{}", txt.display())
    );
    assert!(h.host.file_system_event("create", &workspace.join("notes").join("a.md")));
    let unexpected = h.wait_for(Duration::from_millis(250), |e| {
        matches!(e, ExtHostEvent::Message { .. })
    });
    assert!(unexpected.is_none(), "non-matching pattern fired: {unexpected:?}");

    let ignored = workspace.join("ignored").join("a.log");
    assert!(h.host.file_system_event("create", &ignored));
    let unexpected = h.wait_for(Duration::from_millis(250), |e| {
        matches!(e, ExtHostEvent::Message { .. })
    });
    assert!(unexpected.is_none(), "ignored create event fired: {unexpected:?}");
    assert!(h.host.file_system_event("change", &ignored));
    assert_eq!(
        wait_info_message(&mut h, timeout, "ignored-change:"),
        format!("ignored-change:{}", ignored.display())
    );

    assert!(h.host.file_system_event("delete", &txt));
    assert_eq!(
        wait_info_message(&mut h, timeout, "txt-delete:"),
        format!("txt-delete:{}", txt.display())
    );

    assert!(h.host.execute_command("sample.disposeWatcher", 1));
    let done = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::CommandResult { request_id, .. } if *request_id == 1))
        .expect("dispose command should finish");
    assert!(matches!(done, ExtHostEvent::CommandResult { ok: true, .. }));
    let timeout_delete = Duration::from_millis(250);
    assert!(h.host.file_system_event("change", &txt));
    let after = h.wait_for(timeout_delete, |e| {
        matches!(e, ExtHostEvent::Message { .. })
    });
    assert!(after.is_none(), "disposed watcher fired: {after:?}");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn virtual_document_and_filesystem_providers_work() {
    let root = temp_root("providers");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  let content = 'first-content';
  const changeEmitter = new vscode.EventEmitter();
  const contentDisposable = vscode.workspace.registerTextDocumentContentProvider('vtest', {
    onDidChange: changeEmitter.event,
    provideTextDocumentContent(uri) {
      return content + '@' + uri.path;
    },
  });

  const files = new Map();
  const dirs = new Set(['/']);
  const fsDisposable = vscode.workspace.registerFileSystemProvider('memfs', {
    watch() { return new vscode.Disposable(() => {}); },
    stat(uri) {
      if (files.has(uri.path)) {
        const data = files.get(uri.path);
        return { type: vscode.FileType.File, ctime: 1, mtime: 2, size: data.length };
      }
      if (dirs.has(uri.path)) {
        return { type: vscode.FileType.Directory, ctime: 1, mtime: 2, size: 0 };
      }
      throw vscode.FileSystemError.FileNotFound(uri);
    },
    readDirectory(uri) {
      const prefix = uri.path.endsWith('/') ? uri.path : uri.path + '/';
      const result = [];
      for (const p of files.keys()) {
        if (p.startsWith(prefix) && !p.slice(prefix.length).includes('/')) {
          result.push([p.slice(prefix.length), vscode.FileType.File]);
        }
      }
      for (const p of dirs) {
        if (p.startsWith(prefix) && p !== prefix && !p.slice(prefix.length).includes('/')) {
          result.push([p.slice(prefix.length), vscode.FileType.Directory]);
        }
      }
      return result.sort((a, b) => a[0].localeCompare(b[0]));
    },
    createDirectory(uri) { dirs.add(uri.path); },
    readFile(uri) {
      if (!files.has(uri.path)) throw vscode.FileSystemError.FileNotFound(uri);
      return files.get(uri.path);
    },
    writeFile(uri, data) { files.set(uri.path, new Uint8Array(data)); },
    delete(uri, options) {
      if (files.delete(uri.path)) return;
      if (dirs.delete(uri.path)) return;
      throw vscode.FileSystemError.FileNotFound(uri);
    },
    rename(oldUri, newUri, options) {
      if (!files.has(oldUri.path)) throw vscode.FileSystemError.FileNotFound(oldUri);
      files.set(newUri.path, files.get(oldUri.path));
      files.delete(oldUri.path);
    },
    copy(source, target, options) {
      if (!files.has(source.path)) throw vscode.FileSystemError.FileNotFound(source);
      files.set(target.path, new Uint8Array(files.get(source.path)));
    },
  }, { isWritable: true });

  const roDisposable = vscode.workspace.registerFileSystemProvider('romem', {
    watch() { return new vscode.Disposable(() => {}); },
    stat() { return { type: vscode.FileType.File, ctime: 0, mtime: 0, size: 0 }; },
    readDirectory() { return []; },
    createDirectory() {},
    readFile() { return new Uint8Array(); },
    writeFile() {},
    delete() {},
    rename() {},
    copy() {},
  }, { isWritable: false });

  (async () => {
    try {
      const uri = vscode.Uri.parse('vtest:/note.txt');
      const doc = await vscode.workspace.openTextDocument(uri);
      const listed = vscode.workspace.textDocuments.some(
        (d) => d.uri.toString() === 'vtest:/note.txt'
      );
      const byString = await vscode.workspace.openTextDocument('vtest:/note.txt');
      vscode.window.showInformationMessage(
        'vcontent:' + doc.uri.scheme + '|' + doc.getText() + '|' + listed + '|' + byString.getText()
      );

      const changed = new Promise((resolve) => {
        const sub = vscode.workspace.onDidChangeTextDocument((event) => {
          if (event.document.uri.toString() === uri.toString()) {
            sub.dispose();
            resolve(event.document.getText() + '|' + event.document.version);
          }
        });
      });
      content = 'second';
      changeEmitter.fire(uri);
      const changedText = await Promise.race([
        changed,
        new Promise((resolve) => setTimeout(() => resolve('timeout'), 2000)),
      ]);
      vscode.window.showInformationMessage('vchanged:' + changedText);

      const dirUri = vscode.Uri.parse('memfs:/dir');
      await vscode.workspace.fs.createDirectory(dirUri);
      const aUri = vscode.Uri.parse('memfs:/dir/a.txt');
      const bUri = vscode.Uri.parse('memfs:/dir/b.txt');
      const cUri = vscode.Uri.parse('memfs:/dir/c.txt');
      await vscode.workspace.fs.writeFile(aUri, Buffer.from('hello'));
      await vscode.workspace.fs.appendFile(aUri, Buffer.from('-more'));
      const read = Buffer.from(await vscode.workspace.fs.readFile(aUri)).toString();
      const st = await vscode.workspace.fs.stat(aUri);
      const entries = (await vscode.workspace.fs.readDirectory(dirUri))
        .map((e) => e[0] + ':' + e[1])
        .join(',');
      await vscode.workspace.fs.copy(aUri, bUri, { overwrite: true });
      await vscode.workspace.fs.rename(bUri, cUri, { overwrite: true });
      const cText = (await vscode.workspace.openTextDocument(cUri)).getText();
      await vscode.workspace.fs.delete(aUri);
      const remaining = (await vscode.workspace.fs.readDirectory(dirUri))
        .map((e) => e[0])
        .join(',');
      vscode.window.showInformationMessage(
        'vfs:' + read + '|' + st.type + '|' + st.size + '|' + entries + '|' + cText + '|' +
        remaining + '|' + vscode.workspace.fs.isWritableFileSystem('memfs') + ':' +
        vscode.workspace.fs.isWritableFileSystem('romem') + ':' +
        vscode.workspace.fs.isWritableFileSystem('file') + ':' +
        String(vscode.workspace.fs.isWritableFileSystem('nope'))
      );

      const viaString = await vscode.workspace.openTextDocument('memfs:/dir/c.txt');
      vscode.window.showInformationMessage(
        'vfsstr:' + viaString.getText() + ':' + viaString.uri.scheme
      );

      contentDisposable.dispose();
      fsDisposable.dispose();
      roDisposable.dispose();
      vscode.window.showInformationMessage(
        'vdisposed:' + vscode.workspace.fs.isWritableFileSystem('memfs') + ':' +
        vscode.workspace.fs.isWritableFileSystem('romem')
      );
    } catch (err) {
      vscode.window.showErrorMessage('vfail:' + (err && err.stack ? err.stack : err));
    }
  })();
};
"#;

    write_extension(
        &extensions_dir,
        "providers",
        &json!({
            "name": "providers-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onStartupFinished"]
        }),
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    assert_eq!(
        wait_info_message(&mut h, timeout, "vcontent:"),
        "vcontent:vtest|first-content@/note.txt|true|first-content@/note.txt"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "vchanged:"),
        "vchanged:second@/note.txt|2"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "vfs:"),
        "vfs:hello-more|1|10|a.txt:1|hello-more|c.txt|true:false:true:undefined"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "vfsstr:"),
        "vfsstr:hello-more:memfs"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "vdisposed:"),
        "vdisposed:undefined:undefined"
    );
    let failed = h.wait_for(Duration::from_millis(100), |e| {
        matches!(e, ExtHostEvent::Message { level, text } if level == "error" && text.starts_with("vfail:"))
    });
    assert!(failed.is_none(), "provider fixture failed: {failed:?}");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn extension_inline_completion_provider_protocol() {
    let root = temp_root("inline");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  vscode.languages.registerInlineCompletionItemProvider('langtest', {
    provideInlineCompletionItems(document, position, context, token) {
      const selected = context.selectedCompletionInfo;
      const selectedOk = selected ? selected.range instanceof vscode.Range : null;
      vscode.window.showInformationMessage(
        'inline-ctx:' + context.triggerKind + ':' +
        (selected ? selected.text : 'none') + ':' +
        (selected ? selectedOk + ':' + selected.range.start.line + ',' +
          selected.range.start.character + '-' + selected.range.end.line + ',' +
          selected.range.end.character : 'none') + ':' +
        position.line + ',' + position.character + ':' + token.isCancellationRequested
      );
      if (document.getText().startsWith('ERROR')) {
        throw new Error('boom-inline');
      }
      if (context.triggerKind === vscode.InlineCompletionTriggerKind.Automatic) {
        return [new vscode.InlineCompletionItem(new vscode.SnippetString('auto ${1:x} $0'))];
      }
      const first = new vscode.InlineCompletionItem(
        'hello world',
        new vscode.Range(0, 1, 0, 3),
        new vscode.Command('Run Inline', 'sample.inlineCommand', 7, 'x')
      );
      first.filterText = 'hello';
      first.completeBracketPairs = true;
      const second = new vscode.InlineCompletionItem(
        new vscode.SnippetString('fn ${1:name}()'),
        new vscode.Range(0, 0, 0, 0)
      );
      return new vscode.InlineCompletionList([first, second]);
    }
  });
  vscode.languages.registerInlineCompletionItemProvider('other-inline', {
    provideInlineCompletionItems() {
      return [new vscode.InlineCompletionItem('wrong')];
    }
  });
  return {};
};
"#;

    write_extension(
        &extensions_dir,
        "inline-ext",
        &json!({
            "name": "inline-ext",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onLanguage:langtest"]
        }),
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    let doc_path = workspace.join("doc.langtest");
    assert!(h
        .host
        .did_open(&doc_path, "langtest", "hello world\nsecond line\n", 1));
    let error_path = workspace.join("error.langtest");
    assert!(h.host.did_open(&error_path, "langtest", "ERROR inline\n", 1));
    let other_path = workspace.join("other.nomatch");
    assert!(h.host.did_open(&other_path, "nomatch", "x\n", 1));

    // Invoke: InlineCompletionList with range, command, filterText,
    // completeBracketPairs and SnippetString normalization.
    assert!(h.host.request_language(
        1,
        "inlineCompletion",
        &doc_path,
        "langtest",
        0,
        2,
        None,
        json!({
            "triggerKind": 0,
            "selectedCompletionInfo": {
                "range": {
                    "start": { "line": 0, "character": 1 },
                    "end": { "line": 0, "character": 2 }
                },
                "text": "he"
            }
        }),
    ));
    let (kind, matched, ok, result, error) = wait_language_response(&mut h, 1, timeout);
    assert_eq!(kind, "inlineCompletion");
    assert!(matched, "inline provider should match langtest");
    assert!(ok, "inline completion failed: {error:?}");
    let items = result.as_array().expect("inline completion items array");
    assert_eq!(items.len(), 2, "items: {items:?}");
    assert_eq!(items[0]["insertText"], json!("hello world"));
    assert_eq!(items[0]["filterText"], json!("hello"));
    assert_eq!(items[0]["completeBracketPairs"], json!(true));
    assert_eq!(
        items[0]["range"],
        json!({
            "start": { "line": 0, "character": 1 },
            "end": { "line": 0, "character": 3 }
        })
    );
    assert_eq!(
        items[0]["command"],
        json!({
            "command": "sample.inlineCommand",
            "title": "Run Inline",
            "arguments": [7, "x"]
        })
    );
    assert_eq!(items[1]["insertText"], json!("fn ${1:name}()"));
    assert_eq!(items[1]["snippet"], json!(true));
    assert_eq!(
        items[1]["range"],
        json!({
            "start": { "line": 0, "character": 0 },
            "end": { "line": 0, "character": 0 }
        })
    );
    let context_message = wait_info_message(&mut h, timeout, "inline-ctx:0:he:true:0,1-0,2:0,2:false");
    assert!(context_message.starts_with("inline-ctx:"));

    // Automatic trigger: array result shape, no range/command, snippet flag.
    assert!(h.host.request_language(
        2,
        "inlineCompletion",
        &doc_path,
        "langtest",
        0,
        1,
        None,
        json!({ "triggerKind": 1 }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 2, timeout);
    assert!(matched);
    assert!(ok, "automatic inline completion failed: {error:?}");
    let auto_items = result.as_array().expect("auto items array");
    assert_eq!(auto_items.len(), 1, "auto items: {auto_items:?}");
    assert_eq!(auto_items[0]["insertText"], json!("auto ${1:x} $0"));
    assert_eq!(auto_items[0]["snippet"], json!(true));
    assert!(auto_items[0].get("range").is_none());
    assert!(auto_items[0].get("command").is_none());
    wait_info_message(&mut h, timeout, "inline-ctx:1:none:none:0,1:false");

    // No provider matches the requested language/document.
    assert!(h.host.request_language(
        3,
        "inlineCompletion",
        &other_path,
        "nomatch",
        0,
        0,
        None,
        json!({ "triggerKind": 0 }),
    ));
    let (kind, matched, ok, result, _) = wait_language_response(&mut h, 3, timeout);
    assert_eq!(kind, "inlineCompletion");
    assert!(!matched, "no inline provider should match nomatch");
    assert!(ok);
    assert_eq!(result, Value::Null);

    // A throwing provider reports ok:false with its error message.
    assert!(h.host.request_language(
        4,
        "inlineCompletion",
        &error_path,
        "langtest",
        0,
        0,
        None,
        json!({ "triggerKind": 0 }),
    ));
    let (_, matched, ok, result, error) = wait_language_response(&mut h, 4, timeout);
    assert!(matched);
    assert!(!ok, "throwing provider should fail");
    assert_eq!(result, Value::Null);
    assert!(
        error.as_deref().unwrap_or("").contains("boom-inline"),
        "error: {error:?}"
    );

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn extension_storage_and_secrets_persist_across_restarts() {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_root("storage-persist");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    let storage_dir = root.join("User");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&storage_dir).unwrap();

    let source = r#"
const vscode = require('vscode');
const fs = require('fs');
const path = require('path');

exports.activate = function (context) {
  context.secrets.onDidChange((e) => {
    vscode.window.showInformationMessage('secretChanged:' + e.key);
  });
  vscode.commands.registerCommand('sample.write', async () => {
    await context.globalState.update('greeting', 'g1');
    await context.workspaceState.update('opened', 'w1');
    fs.writeFileSync(path.join(context.globalStoragePath, 'global-marker.txt'), 'g');
    fs.writeFileSync(path.join(context.storagePath, 'workspace-marker.txt'), 'w');
    fs.writeFileSync(path.join(context.logPath, 'log-marker.txt'), 'l');
    await context.secrets.store('token', 's3cr3t');
    vscode.window.showInformationMessage(
      'paths:' + (context.globalStorageUri ? context.globalStorageUri.scheme : 'none') + ':' +
      (context.storageUri && context.storageUri.fsPath === context.storagePath) + ':' +
      context.extensionMode
    );
    return true;
  });
  vscode.commands.registerCommand('sample.read', async () => {
    const greeting = context.globalState.get('greeting', 'none');
    const opened = context.workspaceState.get('opened', 'none');
    const token = await context.secrets.get('token');
    vscode.window.showInformationMessage('persisted:' + greeting + ':' + opened + ':' + String(token));
    return { greeting, opened, token };
  });
  vscode.commands.registerCommand('sample.clear', async () => {
    await context.secrets.delete('token');
    const token = await context.secrets.get('token');
    vscode.window.showInformationMessage('cleared:' + String(token));
  });
};
"#;
    write_extension(
        &extensions_dir,
        "persist",
        &json!({
            "name": "persist",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": [
                "onCommand:sample.write",
                "onCommand:sample.read",
                "onCommand:sample.clear"
            ],
            "contributes": {
                "commands": [
                    { "command": "sample.write", "title": "Write" },
                    { "command": "sample.read", "title": "Read" },
                    { "command": "sample.clear", "title": "Clear" }
                ]
            }
        }),
        "index.js",
        source,
    );

    let timeout = Duration::from_secs(10);
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir.clone()),
        workspace_root: Some(workspace.clone()),
        storage_dir: Some(storage_dir.clone()),
        ..Default::default()
    });
    h.wait_ready(timeout);

    assert!(h.host.execute_command("sample.write", 1));
    let changed = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("secretChanged:"))
        })
        .expect("secrets.onDidChange should fire on store");
    match changed {
        ExtHostEvent::Message { text, .. } => assert_eq!(text, "secretChanged:token"),
        other => unreachable!("unexpected: {other:?}"),
    }
    let paths = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("paths:"))
        })
        .expect("write command should report storage paths");
    match paths {
        ExtHostEvent::Message { text, .. } => assert_eq!(text, "paths:file:true:1"),
        other => unreachable!("unexpected: {other:?}"),
    }
    let result = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::CommandResult { request_id: 1, .. }))
        .expect("write command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(h.shutdown_and_wait(timeout), Some(0));

    // Files on disk are under the configured storage root.
    let global_dir = storage_dir.join("globalStorage").join("acme.persist");
    let workspace_dir_root = storage_dir.join("workspaceStorage");
    let workspace_hash = fs::read_dir(&workspace_dir_root)
        .unwrap()
        .flatten()
        .find(|e| e.path().is_dir())
        .map(|e| e.path())
        .expect("workspace storage hash directory");
    let workspace_dir = workspace_hash.join("acme.persist");
    let log_dir = storage_dir.join("logs").join("acme.persist");
    assert!(global_dir.join("global-marker.txt").is_file());
    assert!(workspace_dir.join("workspace-marker.txt").is_file());
    assert!(log_dir.join("log-marker.txt").is_file());

    let global_state: Value =
        serde_json::from_str(&fs::read_to_string(global_dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(global_state["greeting"], json!("g1"));
    let workspace_state: Value =
        serde_json::from_str(&fs::read_to_string(workspace_dir.join("state.json")).unwrap())
            .unwrap();
    assert_eq!(workspace_state["opened"], json!("w1"));

    let secrets_path = storage_dir
        .join("globalStorage")
        .join("_secrets")
        .join("acme.persist.json");
    assert!(secrets_path.is_file());
    let mode = fs::metadata(&secrets_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "secrets file should be 0600");
    let secrets: Value = serde_json::from_str(&fs::read_to_string(&secrets_path).unwrap()).unwrap();
    assert_eq!(secrets["token"], json!("s3cr3t"));

    // Restarting the host against the same workspace/storage reads the state back.
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        storage_dir: Some(storage_dir.clone()),
        ..Default::default()
    });
    h.wait_ready(timeout);
    assert!(h.host.execute_command("sample.read", 2));
    let persisted = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("persisted:"))
        })
        .expect("read command should report persisted state");
    match persisted {
        ExtHostEvent::Message { text, .. } => assert_eq!(text, "persisted:g1:w1:s3cr3t"),
        other => unreachable!("unexpected: {other:?}"),
    }
    let result = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::CommandResult { request_id: 2, .. }))
        .expect("read command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }

    assert!(h.host.execute_command("sample.clear", 3));
    let deleted = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("secretChanged:"))
        })
        .expect("secrets.onDidChange should fire on delete");
    match deleted {
        ExtHostEvent::Message { text, .. } => assert_eq!(text, "secretChanged:token"),
        other => unreachable!("unexpected: {other:?}"),
    }
    let cleared = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("cleared:"))
        })
        .expect("clear command should report secret");
    match cleared {
        ExtHostEvent::Message { text, .. } => assert_eq!(text, "cleared:undefined"),
        other => unreachable!("unexpected: {other:?}"),
    }
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::CommandResult { request_id: 3, .. })
    });
    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn activation_events_implicit_language_workspace_and_debug() {
    let root = temp_root("activation-events");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(workspace.join("sub")).unwrap();
    fs::write(workspace.join("marker.trigger"), "x").unwrap();

    // No explicit activationEvents: implicit onCommand/onLanguage/onView from
    // contributions must activate this extension.
    write_extension(
        &extensions_dir,
        "implicit",
        &json!({
            "name": "implicit-ext",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "contributes": {
                "commands": [{ "command": "implicit.run", "title": "Run" }],
                "languages": [{ "id": "langtest", "extensions": [".langtest"] }],
                "views": { "explorer": [{ "id": "implicit.view", "name": "Implicit View" }] }
            }
        }),
        "index.js",
        r#"
const vscode = require('vscode');
exports.activate = function (context) {
  vscode.window.showInformationMessage('activated:implicit');
  context.subscriptions.push(vscode.workspace.onDidOpenTextDocument((doc) => {
    vscode.window.showInformationMessage('opened:' + doc.languageId);
  }));
  context.subscriptions.push(vscode.commands.registerCommand('implicit.run', () => 'implicit-ok'));
  context.subscriptions.push(vscode.languages.registerHoverProvider('langtest', {
    provideHover() { return new vscode.Hover('implicit-hover'); }
  }));
  context.subscriptions.push(vscode.window.registerTreeDataProvider('implicit.view', {
    getTreeItem: (item) => item,
    getChildren: () => [new vscode.TreeItem('Implicit Leaf')]
  }));
};
"#,
    );

    write_extension(
        &extensions_dir,
        "workspace-match",
        &json!({
            "name": "workspace-match",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["workspaceContains:**/*.trigger"]
        }),
        "index.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.window.showInformationMessage('activated:workspace');
};
"#,
    );

    write_extension(
        &extensions_dir,
        "workspace-miss",
        &json!({
            "name": "workspace-miss",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["workspaceContains:**/*.never"]
        }),
        "index.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.window.showInformationMessage('activated:nomatch');
};
"#,
    );

    write_extension(
        &extensions_dir,
        "debug-resolve",
        &json!({
            "name": "debug-resolve",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["onDebugResolve:mock"]
        }),
        "index.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.window.showInformationMessage('activated:debug');
};
"#,
    );

    write_extension(
        &extensions_dir,
        "view-only",
        &json!({
            "name": "view-only",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "contributes": {
                "views": { "explorer": [{ "id": "viewonly.view", "name": "View Only" }] }
            }
        }),
        "index.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.window.showInformationMessage('activated:view');
  vscode.window.registerTreeDataProvider('viewonly.view', {
    getTreeItem: (item) => item,
    getChildren: () => [new vscode.TreeItem('View Only Leaf')]
  });
};
"#,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    // Implicit onView from contributes.views activates when children are requested.
    assert!(h.host.request_tree_children("viewonly.view", None, 3));
    h.wait_for(timeout, |e| matches!(e, ExtHostEvent::Message { text, .. } if text == "activated:view"))
        .expect("contributed view should implicitly activate extension on tree request");
    let tree = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::TreeChildren { request_id: 3, .. }))
        .expect("tree children response");
    match tree {
        ExtHostEvent::TreeChildren { items, error, .. } => {
            assert!(error.is_none(), "tree error: {error:?}");
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].label, "View Only Leaf");
        }
        _ => unreachable!(),
    }

    // workspaceContains activation happens after Ready; non-matching stays off.
    let matched = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::Message { text, .. } if text == "activated:workspace"))
        .expect("workspaceContains matching extension should activate");
    match matched {
        ExtHostEvent::Message { text, .. } => assert_eq!(text, "activated:workspace"),
        _ => unreachable!(),
    }

    // onLanguage fires on document open before onDidOpenTextDocument listeners,
    // and the implicit language activation also makes the hover provider work.
    let doc_path = workspace.join("doc.langtest");
    assert!(h.host.did_open(&doc_path, "langtest", "hello\n", 1));
    h.wait_for(timeout, |e| matches!(e, ExtHostEvent::Message { text, .. } if text == "activated:implicit"))
        .expect("contributed language should implicitly activate extension on didOpen");
    h.wait_for(timeout, |e| matches!(e, ExtHostEvent::Message { text, .. } if text == "opened:langtest"))
        .expect("onDidOpenTextDocument should fire after onLanguage activation");
    assert!(h
        .host
        .request_language(1, "hover", &doc_path, "langtest", 0, 0, None, json!({})));
    let (_, matched_hover, ok, result, error) = wait_language_response(&mut h, 1, timeout);
    assert!(matched_hover, "hover provider should match");
    assert!(ok, "hover failed: {error:?}");
    assert_eq!(result["contents"]["value"], json!("implicit-hover"));

    // Implicit onCommand from contributes.commands (also activates any
    // still-inactive in-progress extension on first command execution).
    assert!(h.host.execute_command("implicit.run", 2));
    let result_event = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::CommandResult { request_id: 2, .. }))
        .expect("implicit command result");
    match result_event {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "implicit command failed: {error:?}"),
        _ => unreachable!(),
    }

    // onDebugResolve:<type> activates when a matching debug session starts.
    h.host.send(ExtHostMessage::DebugState {
        active_session: Some(ExtDebugSession {
            id: "debug-1".into(),
            debug_type: "mock".into(),
            name: "Mock".into(),
            configuration: json!({ "type": "mock", "name": "Mock" }),
            workspace_folder: Some(workspace.clone()),
        }),
        breakpoints: Vec::new(),
    });
    h.wait_for(timeout, |e| matches!(e, ExtHostEvent::Message { text, .. } if text == "activated:debug"))
        .expect("onDebugResolve should activate extension");

    // Give the workspace-contains scan time to settle, then verify the
    // non-matching extension never activated.
    std::thread::sleep(Duration::from_millis(200));
    let unexpected = h.wait_for(Duration::from_millis(50), |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "activated:nomatch")
    });
    assert!(unexpected.is_none(), "non-matching workspaceContains extension activated");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn contributed_configuration_defaults_inspect_language_and_update_ack() {
    let root = temp_root("config-contrib");
    let extensions_dir = root.join("extensions");
    fs::create_dir_all(&extensions_dir).unwrap();

    let manifest = json!({
        "name": "cfg-contrib",
        "publisher": "acme",
        "version": "0.1.0",
        "main": "index.js",
        "activationEvents": ["onStartupFinished"],
        "contributes": {
            "commands": [{ "command": "sample.updateCfg", "title": "Update Settings" }],
            "configuration": [{
                "title": "Sample",
                "properties": {
                    "sample.mode": {
                        "type": "string",
                        "default": "balanced",
                        "enum": ["fast", "balanced"],
                        "description": "Mode"
                    },
                    "sample.pythonDefault": {
                        "type": "number",
                        "default": 4,
                        "scope": "language-overridable",
                        "description": "Per-language default"
                    },
                    "sample.pythonOnly": {
                        "type": "number",
                        "default": 4,
                        "scope": "language-overridable"
                    },
                    "sample.onlyGeneral": {
                        "type": "number",
                        "default": 4,
                        "scope": "language-overridable"
                    },
                    "sample.fixed": {
                        "type": "number",
                        "default": 10,
                        "scope": "window"
                    }
                }
            }],
            "configurationDefaults": {
                "python": {
                    "sample.pythonDefault": 2,
                    "sample.pythonOnly": 2,
                    "sample.onlyGeneral": 2,
                    "sample.fixed": 99
                }
            }
        }
    });

    let source = r#"
const vscode = require('vscode');
exports.activate = function (context) {
  const cfg = vscode.workspace.getConfiguration('sample');
  const py = vscode.workspace.getConfiguration('sample', { languageId: 'python' });
  const inspectMode = cfg.inspect('mode');
  const inspectPy = py.inspect('pythonOnly');
  const section = cfg.get();
  vscode.window.showInformationMessage('initial:' + JSON.stringify({
    mode: cfg.get('mode'),
    missing: cfg.get('missing', 'fallback'),
    hasMode: cfg.has('mode'),
    hasNope: cfg.has('nope'),
    globalPy: cfg.get('pythonOnly'),
    pyPy: py.get('pythonOnly'),
    pyDefault: py.get('pythonDefault'),
    globalPyDefault: cfg.get('pythonDefault'),
    onlyGeneral: py.get('onlyGeneral'),
    pyFixed: py.get('fixed'),
    sectionMode: section.mode,
    inspectModeDefault: inspectMode.defaultValue,
    inspectModeGlobal: inspectMode.globalValue === undefined ? 'undefined' : inspectMode.globalValue,
    inspectPyDefault: inspectPy.defaultValue,
    inspectPyLangDefault: inspectPy.defaultLanguageValue,
    inspectPyGlobalLang: inspectPy.globalLanguageValue
  }));
  context.subscriptions.push(vscode.commands.registerCommand('sample.updateCfg', async () => {
    await cfg.update('mode', 'fast');
    const afterUpdate = cfg.get('mode');
    await cfg.update('mode', undefined);
    const afterDelete = cfg.get('mode');
    let failure = 'none';
    try {
      await cfg.update('mode', 'broken');
    } catch (err) {
      failure = err && err.message ? err.message : String(err);
    }
    const afterFailure = cfg.get('mode');
    vscode.window.showInformationMessage('updated:' + JSON.stringify({
      afterUpdate, afterDelete, failure, afterFailure
    }));
  }));
};
"#;

    write_extension(
        &extensions_dir,
        "cfg-contrib",
        &manifest,
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        settings: json!({
            "sample.pythonOnly": 8,
            "sample.onlyGeneral": 8,
            "[python]": { "sample.pythonOnly": 6 }
        }),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    let initial = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("initial:"))
        })
        .expect("initial configuration summary");
    let initial_json: serde_json::Value = match &initial {
        ExtHostEvent::Message { text, .. } => {
            serde_json::from_str(text.strip_prefix("initial:").unwrap()).unwrap()
        }
        other => unreachable!("unexpected: {other:?}"),
    };
    assert_eq!(initial_json["mode"], "balanced");
    assert_eq!(initial_json["missing"], "fallback");
    assert_eq!(initial_json["hasMode"], true);
    assert_eq!(initial_json["hasNope"], false);
    assert_eq!(initial_json["globalPy"], 8);
    assert_eq!(initial_json["pyPy"], 6, "language override wins over general explicit setting");
    assert_eq!(initial_json["pyDefault"], 2, "language default applies when no explicit value");
    assert_eq!(initial_json["globalPyDefault"], 4, "contributed default applies without language");
    assert_eq!(initial_json["onlyGeneral"], 8, "explicit general setting beats language default");
    assert_eq!(initial_json["pyFixed"], 10, "non-language-overridable default ignored");
    assert_eq!(initial_json["sectionMode"], "balanced", "section get() includes defaults");
    assert_eq!(initial_json["inspectModeDefault"], "balanced");
    assert_eq!(initial_json["inspectModeGlobal"], "undefined");
    assert_eq!(initial_json["inspectPyDefault"], 4);
    assert_eq!(initial_json["inspectPyLangDefault"], 2);
    assert_eq!(initial_json["inspectPyGlobalLang"], 6);

    assert!(h.host.execute_command("sample.updateCfg", 44));

    // First update succeeds: persist "fast" and send the refreshed snapshot
    // back before acknowledging. An omitted ConfigurationTarget defaults to
    // Workspace (2) in the shim.
    let first = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::SettingUpdate { .. }))
        .expect("setting update 1");
    let request_id = match first {
        ExtHostEvent::SettingUpdate {
            request_id,
            key,
            value,
            target,
        } => {
            assert_eq!(key, "sample.mode");
            assert_eq!(value, json!("fast"));
            assert_eq!(target, Some(2));
            request_id
        }
        other => unreachable!("unexpected: {other:?}"),
    };
    h.host.update_settings(json!({
        "sample.pythonOnly": 8,
        "sample.onlyGeneral": 8,
        "[python]": { "sample.pythonOnly": 6 },
        "sample.mode": "fast"
    }));
    assert!(h.host.ack_setting_update(request_id, true, None));

    // Deleting by updating with undefined sends a null value.
    let second = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::SettingUpdate { .. }))
        .expect("setting update 2");
    let request_id = match second {
        ExtHostEvent::SettingUpdate {
            request_id,
            key,
            value,
            target,
        } => {
            assert_eq!(key, "sample.mode");
            assert_eq!(value, serde_json::Value::Null);
            assert_eq!(target, Some(2));
            request_id
        }
        other => unreachable!("unexpected: {other:?}"),
    };
    h.host.update_settings(json!({
        "sample.pythonOnly": 8,
        "sample.onlyGeneral": 8,
        "[python]": { "sample.pythonOnly": 6 }
    }));
    assert!(h.host.ack_setting_update(request_id, true, None));

    // A rejected update restores the optimistic value and rejects update().
    let third = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::SettingUpdate { .. }))
        .expect("setting update 3");
    let request_id = match third {
        ExtHostEvent::SettingUpdate {
            request_id,
            key,
            value,
            target,
        } => {
            assert_eq!(key, "sample.mode");
            assert_eq!(value, json!("broken"));
            assert_eq!(target, Some(2));
            request_id
        }
        other => unreachable!("unexpected: {other:?}"),
    };
    assert!(h
        .host
        .ack_setting_update(request_id, false, Some("permission denied".into())));

    let updated = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("updated:"))
        })
        .expect("updated configuration summary");
    let updated_json: serde_json::Value = match &updated {
        ExtHostEvent::Message { text, .. } => {
            serde_json::from_str(text.strip_prefix("updated:").unwrap()).unwrap()
        }
        other => unreachable!("unexpected: {other:?}"),
    };
    assert_eq!(updated_json["afterUpdate"], "fast");
    assert_eq!(updated_json["afterDelete"], "balanced");
    assert_eq!(updated_json["failure"], "permission denied");
    assert_eq!(updated_json["afterFailure"], "balanced");

    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 44, .. })
        })
        .expect("update command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn nested_configuration_schema_and_settings_publish_context_keys() {
    let root = temp_root("nested-config-context");
    let extensions_dir = root.join("extensions");
    fs::create_dir_all(&extensions_dir).unwrap();

    let manifest = json!({
        "name": "nested-config-ext",
        "publisher": "acme",
        "version": "0.1.0",
        "main": "index.js",
        "activationEvents": [],
        "contributes": {
            "configuration": [{
                "title": "Nested Schema",
                "properties": {
                    "nested.schema": {
                        "type": "object",
                        "properties": {
                            "enabled": { "type": "boolean", "default": true },
                            "level": { "type": "number", "default": 3 },
                            "deep": {
                                "type": "object",
                                "properties": {
                                    "label": { "type": "string", "default": "deep-default" }
                                }
                            }
                        }
                    },
                    "unsafe.schema": {
                        "type": "object",
                        "properties": {
                            "constructor": { "type": "string", "default": "bad" },
                            "__proto__": { "type": "string", "default": "bad" }
                        }
                    }
                }
            }]
        }
    });
    write_extension(
        &extensions_dir,
        "nested-config-ext",
        &manifest,
        "index.js",
        "exports.activate = function () { return {}; };\n",
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        settings: json!({
            "nested.settings": {
                "flag": true,
                "nested": { "count": 2 },
                "items": [1, 2],
                "constructor": "bad",
                "__proto__": "bad"
            },
            "nested.flat.key": "flat-value",
            "uncontributed": {
                "child": "value",
                "deeper": { "leaf": 7 }
            },
            "[python]": {
                "nested.settings": { "flag": false }
            },
            "evil.constructor.flag": true
        }),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    let initial: std::collections::BTreeMap<String, Value> =
        drain_context_keys(&mut h).into_iter().collect();

    assert_eq!(
        initial.get("config.nested.schema"),
        Some(&json!({
            "enabled": true,
            "level": 3,
            "deep": { "label": "deep-default" }
        })),
        "parent schema default should be published"
    );
    assert_eq!(
        initial.get("config.nested.schema.enabled"),
        Some(&json!(true))
    );
    assert_eq!(initial.get("config.nested.schema.level"), Some(&json!(3)));
    assert_eq!(
        initial.get("config.nested.schema.deep"),
        Some(&json!({ "label": "deep-default" }))
    );
    assert_eq!(
        initial.get("config.nested.schema.deep.label"),
        Some(&json!("deep-default"))
    );

    assert_eq!(
        initial.get("config.nested.settings"),
        Some(&json!({
            "flag": true,
            "nested": { "count": 2 },
            "items": [1, 2]
        }))
    );
    assert_eq!(
        initial.get("config.nested.settings.flag"),
        Some(&json!(true))
    );
    assert_eq!(
        initial.get("config.nested.settings.nested"),
        Some(&json!({ "count": 2 }))
    );
    assert_eq!(
        initial.get("config.nested.settings.nested.count"),
        Some(&json!(2))
    );
    assert_eq!(
        initial.get("config.nested.settings.items"),
        Some(&json!([1, 2]))
    );
    assert!(!initial.contains_key("config.nested.settings.items.0"));

    assert_eq!(
        initial.get("config.nested.flat.key"),
        Some(&json!("flat-value"))
    );
    assert_eq!(
        initial.get("config.uncontributed"),
        Some(&json!({ "child": "value", "deeper": { "leaf": 7 } }))
    );
    assert_eq!(
        initial.get("config.uncontributed.child"),
        Some(&json!("value"))
    );
    assert_eq!(
        initial.get("config.uncontributed.deeper.leaf"),
        Some(&json!(7))
    );

    assert!(
        !initial
            .keys()
            .any(|key| key.starts_with("config.[python].")),
        "language override section must not publish nested keys: {:?}",
        initial.keys().collect::<Vec<_>>()
    );
    for key in initial.keys() {
        assert!(
            !key.contains("__proto__")
                && !key.contains("constructor")
                && !key.contains("prototype"),
            "unsafe key leaked into context keys: {key}"
        );
    }
    assert!(!initial.contains_key("config.evil"));

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn nested_config_context_keys_suppress_unchanged_and_unpublish_removed() {
    let root = temp_root("nested-config-diff");
    let extensions_dir = root.join("extensions");
    fs::create_dir_all(&extensions_dir).unwrap();

    let manifest = json!({
        "name": "nested-diff-ext",
        "publisher": "acme",
        "version": "0.1.0",
        "main": "index.js",
        "activationEvents": ["onCommand:demo.ping"],
        "contributes": {
            "commands": [{ "command": "demo.ping", "title": "Ping" }],
            "configuration": {
                "title": "Diff Schema",
                "properties": {
                    "demo.options": {
                        "type": "object",
                        "properties": {
                            "alpha": { "type": "number", "default": 1 },
                            "beta": { "type": "string", "default": "two" }
                        }
                    }
                }
            }
        }
    });
    let source = r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('demo.ping', () => 'pong');
};
"#;
    write_extension(
        &extensions_dir,
        "nested-diff-ext",
        &manifest,
        "index.js",
        source,
    );

    let initial_settings = json!({
        "demo.options": { "alpha": 5, "beta": "custom" },
        "demo.extra": { "keep": 1, "drop": 2 },
        "demo.flat.one": "flat",
        "demo.flat.removed": "gone"
    });
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        settings: initial_settings.clone(),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    let initial: std::collections::BTreeMap<String, Value> =
        drain_context_keys(&mut h).into_iter().collect();
    assert_eq!(
        initial.get("config.demo.options"),
        Some(&json!({ "alpha": 5, "beta": "custom" }))
    );
    assert_eq!(initial.get("config.demo.options.alpha"), Some(&json!(5)));
    assert_eq!(
        initial.get("config.demo.options.beta"),
        Some(&json!("custom"))
    );
    assert_eq!(
        initial.get("config.demo.extra"),
        Some(&json!({ "keep": 1, "drop": 2 }))
    );
    assert_eq!(initial.get("config.demo.extra.keep"), Some(&json!(1)));
    assert_eq!(initial.get("config.demo.extra.drop"), Some(&json!(2)));
    assert_eq!(initial.get("config.demo.flat.one"), Some(&json!("flat")));
    assert_eq!(
        initial.get("config.demo.flat.removed"),
        Some(&json!("gone"))
    );

    // Re-sending the same snapshot must not emit any contextKey events.
    assert!(h.host.update_settings(initial_settings));
    let (ok, error, result) = execute_command_result(&mut h, "demo.ping", 101, timeout);
    assert!(ok, "error: {error:?}");
    assert_eq!(result, Some(json!("pong")));
    let unchanged = drain_context_keys(&mut h);
    assert!(
        unchanged.is_empty(),
        "unchanged settings emitted context keys: {unchanged:?}"
    );

    let updated_settings = json!({
        "demo.options": { "alpha": 6, "beta": "custom" },
        "demo.extra": { "keep": 1 },
        "demo.flat.one": "flat"
    });
    assert!(h.host.update_settings(updated_settings.clone()));
    let (ok, error, _) = execute_command_result(&mut h, "demo.ping", 102, timeout);
    assert!(ok, "error: {error:?}");
    let changes: std::collections::BTreeMap<String, Value> =
        drain_context_keys(&mut h).into_iter().collect();
    assert_eq!(changes.get("config.demo.options.alpha"), Some(&json!(6)));
    assert_eq!(
        changes.get("config.demo.options"),
        Some(&json!({ "alpha": 6, "beta": "custom" }))
    );
    assert_eq!(changes.get("config.demo.extra.drop"), Some(&json!(false)));
    assert_eq!(
        changes.get("config.demo.extra"),
        Some(&json!({ "keep": 1 }))
    );
    assert_eq!(
        changes.get("config.demo.flat.removed"),
        Some(&json!(false))
    );
    assert_eq!(
        changes.len(),
        5,
        "unexpected context key diff: {changes:?}"
    );
    assert!(!changes.contains_key("config.demo.options.beta"));
    assert!(!changes.contains_key("config.demo.extra.keep"));
    assert!(!changes.contains_key("config.demo.flat.one"));

    // Removed keys stay unpublished and do not emit another false event.
    assert!(h.host.update_settings(updated_settings));
    let (ok, error, _) = execute_command_result(&mut h, "demo.ping", 103, timeout);
    assert!(ok, "error: {error:?}");
    let repeated = drain_context_keys(&mut h);
    assert!(
        repeated.is_empty(),
        "removed keys should not republish false: {repeated:?}"
    );

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn contributed_keybindings_and_set_context_work() {
    let root = temp_root("keybindings-context");
    let extensions_dir = root.join("extensions");
    fs::create_dir_all(&extensions_dir).unwrap();

    let manifest = json!({
        "name": "kb-ext",
        "publisher": "acme",
        "version": "0.1.0",
        "main": "index.js",
        "activationEvents": ["onStartupFinished"],
        "contributes": {
            "commands": [
                { "command": "sample.setFlag", "title": "Set Flag" }
            ],
            "keybindings": [
                {
                    "key": "ctrl+alt+k",
                    "command": "sample.setFlag",
                    "when": "sample.flag && editorTextFocus",
                    "mac": "cmd+alt+k",
                    "linux": "ctrl+alt+l",
                    "win": "ctrl+alt+w"
                },
                {
                    "key": "ctrl+alt+x",
                    "command": "sample.flagOn"
                }
            ]
        }
    });
    let source = r#"
const vscode = require('vscode');
exports.activate = async function () {
  await vscode.commands.executeCommand('setContext', 'sample.ready', true);
  vscode.commands.registerCommand('sample.setFlag', async (value) => {
    await vscode.commands.executeCommand('setContext', 'sample.flag', value);
    return 'ok';
  });
};
"#;
    write_extension(
        &extensions_dir,
        "kb-ext",
        &manifest,
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, _commands) = h.wait_ready(timeout);
    let kbs = &extensions[0].keybindings;
    assert_eq!(kbs.len(), 2);
    assert_eq!(kbs[0].key, "ctrl+alt+k");
    assert_eq!(kbs[0].command, "sample.setFlag");
    assert_eq!(kbs[0].when.as_deref(), Some("sample.flag && editorTextFocus"));
    assert_eq!(kbs[0].mac.as_deref(), Some("cmd+alt+k"));
    assert_eq!(kbs[0].linux.as_deref(), Some("ctrl+alt+l"));
    assert_eq!(kbs[0].win.as_deref(), Some("ctrl+alt+w"));
    assert_eq!(kbs[1].when, None);

    let ready = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::ContextKey { key, .. } if key == "sample.ready")
        })
        .expect("activation setContext event");
    match ready {
        ExtHostEvent::ContextKey { key, value } => {
            assert_eq!(key, "sample.ready");
            assert_eq!(value, json!(true));
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    assert!(h.host.execute_command_with_args(
        "sample.setFlag",
        vec![json!(true)],
        61
    ));
    let flag = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::ContextKey { key, .. } if key == "sample.flag")
        })
        .expect("setFlag setContext event");
    match flag {
        ExtHostEvent::ContextKey { key, value } => {
            assert_eq!(key, "sample.flag");
            assert_eq!(value, json!(true));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 61, .. })
        })
        .expect("command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }

    // Clearing the context key emits the new false value.
    assert!(h.host.execute_command_with_args(
        "sample.setFlag",
        vec![json!(false)],
        62
    ));
    let cleared = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::ContextKey { key, value } if key == "sample.flag" && *value == json!(false))
        })
        .expect("cleared context key event");
    match cleared {
        ExtHostEvent::ContextKey { value, .. } => assert_eq!(value, json!(false)),
        other => unreachable!("unexpected: {other:?}"),
    }

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}


#[test]
fn contributed_menus_and_uri_command_args_work() {
    let root = temp_root("menus-uri");
    let extensions_dir = root.join("extensions");
    fs::create_dir_all(&extensions_dir).unwrap();

    let manifest = json!({
        "name": "menu-ext",
        "publisher": "acme",
        "version": "1.0.0",
        "main": "index.js",
        "activationEvents": ["onCommand:ext.ctx"],
        "contributes": {
            "commands": [
                { "command": "ext.ctx", "title": "Context Command", "category": "Menu" }
            ],
            "menus": {
                "editor/context": [
                    { "command": "ext.ctx", "when": "resourceLangId == python", "group": "1_modification" },
                    { "submenu": "ext.sub", "when": "editorTextFocus" }
                ],
                "commandPalette": [
                    { "command": "ext.ctx", "when": "sample.enabled" }
                ],
                "explorer/context": [
                    { "command": "ext.ctx", "group": "navigation" }
                ]
            }
        }
    });
    let source = r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('ext.ctx', function (uri) {
    const isUri = uri instanceof vscode.Uri;
    const value = isUri
      ? `${uri.fsPath}:${uri.scheme}:${uri.query}:${uri.fragment}`
      : String(uri);
    return vscode.window.showInformationMessage(`ctx:${isUri ? 'uri' : 'plain'}:${value}`);
  });
};
"#;
    write_extension(
        &extensions_dir,
        "menu-ext",
        &manifest,
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, _commands) = h.wait_ready(timeout);
    let menus = &extensions[0].menus;
    assert_eq!(menus.len(), 4, "menus: {menus:?}");
    let editor = menus
        .iter()
        .find(|m| m.location == "editor/context" && m.command == "ext.ctx")
        .expect("editor/context command entry");
    assert_eq!(editor.when.as_deref(), Some("resourceLangId == python"));
    assert_eq!(editor.group.as_deref(), Some("1_modification"));
    assert_eq!(editor.extension.as_deref(), Some("acme.menu-ext"));
    let submenu = menus
        .iter()
        .find(|m| m.location == "editor/context" && m.submenu.as_deref() == Some("ext.sub"))
        .expect("editor/context submenu entry");
    assert_eq!(submenu.when.as_deref(), Some("editorTextFocus"));
    let palette = menus
        .iter()
        .find(|m| m.location == "commandPalette")
        .expect("commandPalette entry");
    assert_eq!(palette.command, "ext.ctx");
    assert_eq!(palette.when.as_deref(), Some("sample.enabled"));
    let explorer = menus
        .iter()
        .find(|m| m.location == "explorer/context")
        .expect("explorer/context entry");
    assert_eq!(explorer.command, "ext.ctx");
    assert_eq!(explorer.group.as_deref(), Some("navigation"));

    assert!(h.host.execute_command_with_args(
        "ext.ctx",
        vec![json!({
            "$bucodeUri": true,
            "scheme": "file",
            "authority": "",
            "path": "/tmp/ctx/sample.py",
            "query": "q=1",
            "fragment": "frag"
        })],
        71
    ));
    let message = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::Message { .. }))
        .unwrap_or_else(|| panic!("timed out waiting for message; buffered: {:?}", h.events));
    match message {
        ExtHostEvent::Message { text, .. } => {
            assert_eq!(text, "ctx:uri:/tmp/ctx/sample.py:file:q=1:frag");
        }
        other => unreachable!("unexpected event: {other:?}"),
    }
    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 71, .. })
        })
        .expect("command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected event: {other:?}"),
    }

    // A non-URI argument passes through untouched.
    assert!(h.host.execute_command_with_args("ext.ctx", vec![json!("plain")], 72));
    let message = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::Message { .. }))
        .expect("plain message");
    match message {
        ExtHostEvent::Message { text, .. } => assert_eq!(text, "ctx:plain:plain"),
        other => unreachable!("unexpected event: {other:?}"),
    }

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn runtime_language_configurations_serialize_stack_and_enum_values() {
    let root = temp_root("lang-config");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let main = r#"
const vscode = require('vscode');

let full = null;
let override = null;

exports.activate = function () {
  vscode.commands.registerCommand('langcfg.start', function () {
    const enumText = [
      vscode.IndentAction.None,
      vscode.IndentAction.Indent,
      vscode.IndentAction.IndentOutdent,
      vscode.IndentAction.Outdent,
    ].join(',') + ':' + [
      vscode.SyntaxTokenType.Other,
      vscode.SyntaxTokenType.Comment,
      vscode.SyntaxTokenType.String,
      vscode.SyntaxTokenType.RegEx,
    ].join(',');
    vscode.window.showInformationMessage('langcfg:enum:' + enumText);
    full = vscode.languages.setLanguageConfiguration('acme-cfg-lang', {
      comments: {
        lineComment: { comment: ';;', noIndent: true },
        blockComment: ['/*', '*/'],
      },
      brackets: [['{', '}'], ['(', ')']],
      autoClosingPairs: [
        { open: '"', close: '"', notIn: [vscode.SyntaxTokenType.String] },
        ['(', ')'],
      ],
      wordPattern: /[A-Za-z_][A-Za-z0-9_]*/g,
      indentationRules: {
        increaseIndentPattern: /[{]$/,
        decreaseIndentPattern: /^ *[}]/,
        indentNextLinePattern: /=>$/,
        unIndentedLinePattern: /^\s*#/,
      },
      onEnterRules: [{
        beforeText: /^\s*fn /,
        afterText: /^$/,
        previousLineText: /^fn/,
        action: {
          indentAction: vscode.IndentAction.IndentOutdent,
          appendText: ' * ',
          removeText: 2,
        },
      }],
    });
    override = vscode.languages.setLanguageConfiguration('acme-cfg-lang', {
      comments: { lineComment: '##' },
      onEnterRules: [{
        beforeText: /^x$/,
        action: { indentAction: vscode.IndentAction.Outdent },
      }],
    });
    vscode.window.showInformationMessage('langcfg:started');
  });
  vscode.commands.registerCommand('langcfg.disposeOverride', function () {
    override.dispose();
    vscode.window.showInformationMessage('langcfg:override-disposed');
  });
  vscode.commands.registerCommand('langcfg.disposeFull', function () {
    full.dispose();
    vscode.window.showInformationMessage('langcfg:full-disposed');
  });
};
"#;
    write_extension(
        &extensions_dir,
        "lang-config-ext",
        &json!({
            "name": "lang-config-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": ["onCommand:langcfg.start"],
            "contributes": {
                "commands": [
                    { "command": "langcfg.start", "title": "Start" },
                    { "command": "langcfg.disposeOverride", "title": "Dispose Override" },
                    { "command": "langcfg.disposeFull", "title": "Dispose Full" }
                ]
            }
        }),
        "extension.js",
        main,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);

    assert!(h.host.execute_command("langcfg.start", 1));
    assert_eq!(
        wait_info_message(&mut h, timeout, "langcfg:enum:"),
        "langcfg:enum:0,1,2,3:0,1,2,3"
    );
    let full_config = json!({
        "comments": {
            "lineComment": { "comment": ";;", "noIndent": true },
            "blockComment": ["/*", "*/"]
        },
        "brackets": [["{", "}"], ["(", ")"]],
        "autoClosingPairs": [
            { "open": "\"", "close": "\"", "notIn": [2] },
            { "open": "(", "close": ")" }
        ],
        "wordPattern": "[A-Za-z_][A-Za-z0-9_]*",
        "indentationRules": {
            "increaseIndentPattern": "[{]$",
            "decreaseIndentPattern": "^ *[}]",
            "indentNextLinePattern": "=>$",
            "unIndentedLinePattern": "^\\s*#"
        },
        "onEnterRules": [{
            "beforeText": "^\\s*fn ",
            "afterText": "^$",
            "previousLineText": "^fn",
            "action": {
                "indentAction": 2,
                "appendText": " * ",
                "removeText": 2
            }
        }]
    });
    let first = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::LanguageConfiguration { .. })
        })
        .expect("full language configuration event");
    match first {
        ExtHostEvent::LanguageConfiguration {
            language_id,
            configuration,
        } => {
            assert_eq!(language_id, "acme-cfg-lang");
            assert_eq!(configuration, Some(full_config.clone()));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let second = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::LanguageConfiguration { .. })
        })
        .expect("override language configuration event");
    match second {
        ExtHostEvent::LanguageConfiguration {
            language_id,
            configuration,
        } => {
            assert_eq!(language_id, "acme-cfg-lang");
            assert_eq!(
                configuration,
                Some(json!({
                    "comments": { "lineComment": "##" },
                    "onEnterRules": [{
                        "beforeText": "^x$",
                        "action": { "indentAction": 3 }
                    }]
                }))
            );
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(
        wait_info_message(&mut h, timeout, "langcfg:started"),
        "langcfg:started"
    );

    assert!(h.host.execute_command("langcfg.disposeOverride", 2));
    let restored = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::LanguageConfiguration { .. })
        })
        .expect("restored language configuration event");
    match restored {
        ExtHostEvent::LanguageConfiguration {
            language_id,
            configuration,
        } => {
            assert_eq!(language_id, "acme-cfg-lang");
            assert_eq!(configuration, Some(full_config));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(
        wait_info_message(&mut h, timeout, "langcfg:override-disposed"),
        "langcfg:override-disposed"
    );

    assert!(h.host.execute_command("langcfg.disposeFull", 3));
    let cleared = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::LanguageConfiguration { .. })
        })
        .expect("cleared language configuration event");
    match cleared {
        ExtHostEvent::LanguageConfiguration {
            language_id,
            configuration,
        } => {
            assert_eq!(language_id, "acme-cfg-lang");
            assert_eq!(configuration, None);
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(
        wait_info_message(&mut h, timeout, "langcfg:full-disposed"),
        "langcfg:full-disposed"
    );

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn contributed_languages_and_grammars_are_reported_and_used_by_shim() {
    let root = temp_root("lang-contrib");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(workspace.join("nested")).unwrap();
    fs::write(workspace.join("sample.acmet"), "let x // hi\n").unwrap();
    fs::write(workspace.join("AcmeFile"), "file\n").unwrap();
    fs::write(workspace.join("nested/path.acmepat"), "pat\n").unwrap();
    fs::write(workspace.join("doc.acme2"), "hi\n").unwrap();

    let lang_dir = write_extension(
        &extensions_dir,
        "lang-ext",
        &json!({
            "name": "lang-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "activationEvents": ["onStartupFinished"],
            "contributes": {
                "languages": [{
                    "id": "acmelang",
                    "aliases": ["Acme Lang", "Acme"],
                    "extensions": [".acmet"],
                    "filenames": ["AcmeFile"],
                    "filenamePatterns": ["**/*.acmepat"],
                    "configuration": "./language-configuration.json"
                }],
                "grammars": [{
                    "language": "acmelang",
                    "scopeName": "source.acmelang",
                    "path": "./syntaxes/acme.tmLanguage.json"
                }]
            }
        }),
        "index.js",
        r#"
const vscode = require('vscode');
const nodePath = require('path');
exports.activate = async function () {
  const root = vscode.workspace.workspaceFolders[0].uri.fsPath;
  const langs = await vscode.languages.getLanguages();
  const a = await vscode.workspace.openTextDocument(nodePath.join(root, 'sample.acmet'));
  const b = await vscode.workspace.openTextDocument(nodePath.join(root, 'AcmeFile'));
  const c = await vscode.workspace.openTextDocument(nodePath.join(root, 'nested', 'path.acmepat'));
  const plain = await vscode.workspace.openTextDocument({ content: 'x', language: 'plaintext' });
  vscode.window.showInformationMessage(
    'langinfo:' + (langs.includes('acmelang') ? 'yes' : 'no') + ':' +
    a.languageId + ':' + b.languageId + ':' + c.languageId + ':' + plain.languageId
  );
};
"#,
    );
    fs::create_dir_all(lang_dir.join("syntaxes")).unwrap();
    fs::write(
        lang_dir.join("language-configuration.json"),
        r#"{
            // JSONC comment allowed
            "comments": { "lineComment": "//" }
        }"#,
    )
    .unwrap();
    fs::write(
        lang_dir.join("syntaxes/acme.tmLanguage.json"),
        json!({
            "name": "Acme Lang",
            "scopeName": "source.acmelang",
            "patterns": [
                { "name": "keyword.control.acme", "match": "\\blet\\b" }
            ]
        })
        .to_string(),
    )
    .unwrap();

    write_extension(
        &extensions_dir,
        "lang-only",
        &json!({
            "name": "lang-only",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "index.js",
            "contributes": {
                "languages": [{
                    "id": "acmelangtwo",
                    "aliases": ["Acme Two"],
                    "extensions": [".acme2"]
                }]
            }
        }),
        "index.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.window.showInformationMessage('activated:acme2');
  vscode.workspace.onDidOpenTextDocument(function (doc) {
    vscode.window.showInformationMessage('acme2-opened:' + doc.languageId);
  });
};
"#,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, _commands) = h.wait_ready(timeout);
    let ext = extensions
        .iter()
        .find(|e| e.id == "acme.lang-ext")
        .expect("language extension should be listed");
    assert_eq!(ext.languages.len(), 1);
    let lang = &ext.languages[0];
    assert_eq!(lang.id, "acmelang");
    assert_eq!(lang.aliases, vec!["Acme Lang", "Acme"]);
    assert_eq!(lang.extensions, vec![".acmet"]);
    assert_eq!(lang.filenames, vec!["AcmeFile"]);
    assert_eq!(lang.filename_patterns, vec!["**/*.acmepat"]);
    assert_eq!(
        lang.configuration.as_deref(),
        Some(lang_dir.join("language-configuration.json").as_path())
    );
    assert_eq!(lang.extension.as_deref(), Some("acme.lang-ext"));
    assert_eq!(ext.grammars.len(), 1);
    let grammar = &ext.grammars[0];
    assert_eq!(grammar.language.as_deref(), Some("acmelang"));
    assert_eq!(grammar.scope_name, "source.acmelang");
    assert_eq!(
        grammar.path,
        lang_dir.join("syntaxes/acme.tmLanguage.json")
    );
    assert_eq!(grammar.extension.as_deref(), Some("acme.lang-ext"));

    let info = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::Message { text, .. } if text.starts_with("langinfo:"))
        })
        .expect("extension should report language info");
    match info {
        ExtHostEvent::Message { text, .. } => {
            assert_eq!(
                text,
                "langinfo:yes:acmelang:acmelang:acmelang:plaintext"
            );
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    // A language contributed without explicit activationEvents gets implicit
    // `onLanguage:<id>` activation when a document with that language opens.
    let doc_path = workspace.join("doc.acme2");
    assert!(h.host.did_open(&doc_path, "acmelangtwo", "hi\n", 1));
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "activated:acme2")
    })
    .expect("implicit onLanguage should activate the language extension");
    h.wait_for(timeout, |e| {
        matches!(e, ExtHostEvent::Message { text, .. } if text == "acme2-opened:acmelangtwo")
    })
    .expect("onDidOpenTextDocument should see the contributed language id");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn editor_workspace_clipboard_and_terminal_bridge_work() {
    let root = temp_root("bridge");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let main = r#"
const vscode = require('vscode');
const path = require('path');

exports.activate = function (context) {
  const report = (tag, value) => vscode.window.showInformationMessage('bridge:' + tag + ':' + value);
  context.subscriptions.push(vscode.window.onDidChangeTextEditorSelection(function (event) {
    const s = event.selections[0];
    report('selection', s.anchor.line + ',' + s.anchor.character + '>' + s.active.line + ',' + s.active.character);
  }));
  context.subscriptions.push(vscode.commands.registerCommand('bridge.run', async function () {
    const root = vscode.workspace.rootPath;
    const uri = vscode.Uri.file(path.join(root, 'hello.txt'));
    const editor = await vscode.window.showTextDocument(uri, {
      selection: new vscode.Range(1, 0, 1, 4),
      preserveFocus: true,
      preview: false
    });
    report('open', editor.document.fileName + ':' + editor.document.getText() + ':' +
      editor.selection.anchor.line + ',' + editor.selection.anchor.character + '-' +
      editor.selection.active.line + ',' + editor.selection.active.character);
    const saved = await editor.document.save();
    report('saved', saved);
    const all = await vscode.workspace.saveAll();
    report('saveAll', all);
    const edit = new vscode.WorkspaceEdit();
    edit.replace(uri, new vscode.Range(0, 0, 0, 3), 'HEY');
    const created = vscode.Uri.file(path.join(root, 'new.txt'));
    const oldFile = vscode.Uri.file(path.join(root, 'old.txt'));
    const deleted = vscode.Uri.file(path.join(root, 'gone.txt'));
    edit.createFile(created, { overwrite: true });
    edit.insert(created, new vscode.Position(0, 0), 'created!');
    edit.renameFile(oldFile, vscode.Uri.file(path.join(root, 'moved.txt')), {
      overwrite: true,
      ignoreIfExists: true
    });
    edit.deleteFile(deleted, { ignoreIfNotExists: true });
    const applied = await vscode.workspace.applyEdit(edit);
    report('edit', applied);
    await vscode.env.clipboard.writeText('clip-out');
    const clip = await vscode.env.clipboard.readText();
    report('clip', clip);
    const term = vscode.window.createTerminal({
      name: 'ExtSh',
      cwd: root,
      shellPath: '/bin/sh',
      shellArgs: ['-l'],
      env: { EXT_MARK: 'yes' }
    });
    term.sendText('echo ext-term', true);
    term.show(false);
    term.hide();
    report('term', term.name + ':' + vscode.window.terminals.length + ':' +
      (vscode.window.activeTerminal === term));
    term.dispose();
    const channel = vscode.window.createOutputChannel('Ext Log', { log: true });
    channel.appendLine('plain line');
    channel.info('info msg');
    channel.logLevel = vscode.LogLevel.Trace;
    channel.debug('debug', 1);
    channel.warn('warn msg');
    channel.error('error msg');
    channel.show(true);
    report('output', channel.name + ':' + channel.logLevel);
    report('done', 'ok');
  }));
};
"#;
    write_extension(
        &extensions_dir,
        "bridge-ext",
        &json!({
            "name": "bridge-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": ["onCommand:bridge.run"],
            "contributes": { "commands": [{ "command": "bridge.run", "title": "Bridge Run" }] }
        }),
        "extension.js",
        main,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    let hello_path = workspace.join("hello.txt");
    assert!(h.host.did_open(
        hello_path.clone(),
        "plaintext".to_string(),
        "hello\nworld".to_string(),
        1
    ));
    assert!(h.host.set_active_editor(Some(
        ActiveEditorSnapshot::new(&hello_path, "plaintext", "hello\nworld").with_version(1)
    )));
    assert!(h.host.execute_command("bridge.run", 77));

    let show = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ShowDocument { .. }))
        .expect("showTextDocument request");
    match show {
        ExtHostEvent::ShowDocument {
            request_id,
            path,
            selection,
            preserve_focus,
            preview,
            view_type,
        } => {
            assert_eq!(path, hello_path);
            assert_eq!(
                selection,
                Some(ExtSelection::new(ExtPosition::new(1, 0), ExtPosition::new(1, 4)))
            );
            assert!(preserve_focus);
            assert!(!preview);
            assert_eq!(view_type, None);
            assert!(h.host.set_active_editor(Some(
                ActiveEditorSnapshot::new(&hello_path, "plaintext", "hello\nworld")
                    .with_version(1)
                    .with_selection(ExtSelection::new(
                        ExtPosition::new(1, 0),
                        ExtPosition::new(1, 4)
                    ))
            )));
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let open = wait_info_message(&mut h, timeout, "bridge:open:");
    assert!(
        open.contains("hello\nworld") && open.ends_with(":1,0-1,4"),
        "{open:?}"
    );
    let selection = wait_info_message(&mut h, timeout, "bridge:selection:");
    assert_eq!(selection, "bridge:selection:1,0>1,4");

    let save = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::SaveDocument { .. }))
        .expect("document.save request");
    match save {
        ExtHostEvent::SaveDocument { request_id, path } => {
            assert_eq!(path, hello_path);
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(wait_info_message(&mut h, timeout, "bridge:saved:"), "bridge:saved:true");

    let save_all = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::SaveAll { .. }))
        .expect("saveAll request");
    match save_all {
        ExtHostEvent::SaveAll { request_id, paths } => {
            assert!(paths.contains(&hello_path), "paths: {paths:?}");
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(wait_info_message(&mut h, timeout, "bridge:saveAll:"), "bridge:saveAll:true");

    let edit = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ApplyWorkspaceEdit { .. }))
        .expect("applyEdit request");
    match edit {
        ExtHostEvent::ApplyWorkspaceEdit {
            request_id,
            edits,
            file_operations,
        } => {
            assert_eq!(
                edits,
                vec![
                    ExtWorkspaceTextEdit {
                        path: hello_path.clone(),
                        start: ExtPosition::new(0, 0),
                        end: ExtPosition::new(0, 3),
                        text: "HEY".to_string(),
                    },
                    ExtWorkspaceTextEdit {
                        path: workspace.join("new.txt"),
                        start: ExtPosition::new(0, 0),
                        end: ExtPosition::new(0, 0),
                        text: "created!".to_string(),
                    },
                ]
            );
            assert_eq!(file_operations.len(), 3, "{file_operations:?}");
            assert_eq!(
                file_operations[0],
                ExtFileOperation::Create {
                    path: workspace.join("new.txt"),
                    overwrite: true,
                    ignore_if_exists: false,
                }
            );
            assert_eq!(
                file_operations[1],
                ExtFileOperation::Rename {
                    old_path: workspace.join("old.txt"),
                    new_path: workspace.join("moved.txt"),
                    overwrite: true,
                    ignore_if_exists: true,
                }
            );
            assert_eq!(
                file_operations[2],
                ExtFileOperation::Delete {
                    path: workspace.join("gone.txt"),
                    recursive: false,
                    ignore_if_not_exists: true,
                }
            );
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(wait_info_message(&mut h, timeout, "bridge:edit:"), "bridge:edit:true");

    let clip_write = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ClipboardWrite { .. }))
        .expect("clipboard.writeText request");
    match clip_write {
        ExtHostEvent::ClipboardWrite { request_id, text } => {
            assert_eq!(text, "clip-out");
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let clip_read = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ClipboardRead { .. }))
        .expect("clipboard.readText request");
    match clip_read {
        ExtHostEvent::ClipboardRead { request_id } => {
            assert!(request_id > 0);
            assert!(h.host.ack_request_value(
                request_id,
                true,
                None,
                Value::String("clip-in".to_string())
            ));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(wait_info_message(&mut h, timeout, "bridge:clip:"), "bridge:clip:clip-in");

    let create = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::TerminalCreate { .. }))
        .expect("terminalCreate event");
    let term_id = match create {
        ExtHostEvent::TerminalCreate {
            id,
            name,
            cwd,
            shell_path,
            shell_args,
            env,
            pty,
        } => {
            assert!(!pty);
            assert_eq!(name, "ExtSh");
            assert_eq!(cwd, Some(workspace.clone()));
            assert_eq!(shell_path.as_deref(), Some("/bin/sh"));
            assert_eq!(shell_args, vec!["-l".to_string()]);
            assert_eq!(env.get("EXT_MARK").map(String::as_str), Some("yes"));
            id
        }
        other => unreachable!("unexpected: {other:?}"),
    };
    let send = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::TerminalSendText { .. }))
        .expect("terminalSendText event");
    match send {
        ExtHostEvent::TerminalSendText {
            id,
            text,
            add_newline,
        } => {
            assert_eq!(id, term_id);
            assert_eq!(text, "echo ext-term");
            assert!(add_newline);
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let show = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::TerminalShow { .. }))
        .expect("terminalShow event");
    match show {
        ExtHostEvent::TerminalShow { id, preserve_focus } => {
            assert_eq!(id, term_id);
            assert!(!preserve_focus);
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let hide = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::TerminalHide { .. }))
        .expect("terminalHide event");
    assert!(matches!(hide, ExtHostEvent::TerminalHide { id } if id == term_id));
    assert_eq!(
        wait_info_message(&mut h, timeout, "bridge:term:"),
        "bridge:term:ExtSh:1:true"
    );
    let dispose = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::TerminalDispose { .. }))
        .expect("terminalDispose event");
    assert!(matches!(dispose, ExtHostEvent::TerminalDispose { id } if id == term_id));

    let mut outputs = Vec::new();
    let mut output_show = None;
    let deadline = Instant::now() + timeout;
    while (outputs.len() < 5 || output_show.is_none()) && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = match h.rx.recv_timeout(remaining) {
            Ok(event) => event,
            Err(_) => break,
        };
        match event {
            ExtHostEvent::Output { channel, text } if channel == "Ext Log" => {
                outputs.push(text);
            }
            ExtHostEvent::OutputShow {
                channel,
                preserve_focus,
            } if channel == "Ext Log" => {
                output_show = Some(preserve_focus);
            }
            other => h.events.push(other),
        }
    }
    assert_eq!(
        outputs,
        vec![
            "plain line\n".to_string(),
            "info msg\n".to_string(),
            "debug 1\n".to_string(),
            "warn msg\n".to_string(),
            "error msg\n".to_string(),
        ]
    );
    assert_eq!(output_show, Some(true));
    assert_eq!(
        wait_info_message(&mut h, timeout, "bridge:output:"),
        format!("bridge:output:Ext Log:{}", 1)
    );
    assert_eq!(wait_info_message(&mut h, timeout, "bridge:done:"), "bridge:done:ok");

    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 77, .. })
        })
        .expect("command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }
    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn compatibility_shims_env_l10n_language_status_and_quick_input_work() {
    let root = temp_root("compat-shims");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let main = r#"
const vscode = require('vscode');

exports.activate = function (context) {
  const report = (tag, value) => vscode.window.showInformationMessage('compat:' + tag + ':' + value);
  context.subscriptions.push(vscode.window.onDidChangeActiveColorTheme(function (theme) {
    report('theme', theme.kind);
  }));
  context.subscriptions.push(vscode.commands.registerCommand('compat.run', async function () {
    report('env', JSON.stringify({
      appName: vscode.env.appName,
      appHost: vscode.env.appHost,
      uiKind: vscode.env.uiKind,
      remoteName: vscode.env.remoteName === undefined ? 'undef' : vscode.env.remoteName,
      shell: typeof vscode.env.shell === 'string' && vscode.env.shell.length > 0,
      telemetry: vscode.env.isTelemetryEnabled,
      logLevel: vscode.env.logLevel,
      theme: vscode.window.activeColorTheme.kind,
      focused: vscode.window.state.focused,
      trusted: vscode.workspace.isTrusted
    }));
    report('l10n', [
      vscode.l10n.t('Hi {0} {1}', 'A', 'B'),
      vscode.l10n.t('Hi {name}', { name: 'Z' }),
      vscode.l10n.t({ message: 'X {0}', args: ['Y'], comment: 'c' })
    ].join('|'));
    const opened = await vscode.env.openExternal(vscode.Uri.parse('https://example.com/docs'));
    report('external', opened);
    const externalUri = await vscode.env.asExternalUri(vscode.Uri.parse('http://localhost:1234/a?b=c'));
    report('externalUri', externalUri.toString());

    const item = vscode.languages.createLanguageStatusItem('compat.lang', { language: '*' });
    item.name = 'Compat Lang';
    item.text = 'Ready $(check)';
    item.detail = 'Tooltip detail';
    item.severity = vscode.LanguageStatusSeverity.Warning;
    item.busy = true;
    item.command = { command: 'compat.noop', title: 'Noop' };
    report('status', item.id + ':' + item.severity);
    item.text = 'Updated';
    item.hide();
    item.show();
    item.dispose();

    const pick = vscode.window.createQuickPick();
    pick.items = [{ label: 'One' }, { label: 'Two', description: 'second' }];
    let hidden = 0;
    pick.onDidHide(function () { hidden++; });
    const picked = await new Promise(function (resolve) {
      pick.onDidAccept(function () {
        resolve(pick.selectedItems.map(function (i) { return i.label; }).join(','));
      });
      pick.show();
    });
    report('pick', picked + ':' + hidden);

    const box = vscode.window.createInputBox();
    box.prompt = 'Type a value';
    box.placeholder = 'value';
    box.password = true;
    const typed = await new Promise(function (resolve) {
      box.onDidAccept(function () { resolve(box.value); });
      box.show();
    });
    report('input', typed + ':' + box.password);
    report('done', 'ok');
  }));
};
"#;
    write_extension(
        &extensions_dir,
        "compat-ext",
        &json!({
            "name": "compat-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": ["onCommand:compat.run"],
            "contributes": { "commands": [{ "command": "compat.run", "title": "Compat Run" }] }
        }),
        "extension.js",
        main,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        theme_kind: Some("light".to_string()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    let active_path = workspace.join("main.txt");
    fs::write(&active_path, "hello\n").unwrap();
    assert!(h.host.set_active_editor(Some(ActiveEditorSnapshot::new(
        &active_path,
        "plaintext",
        "hello\n",
    ))));
    assert!(h.host.execute_command("compat.run", 88));

    let env_line = wait_info_message(&mut h, timeout, "compat:env:");
    let env_json: Value = serde_json::from_str(env_line.trim_start_matches("compat:env:")).unwrap();
    assert_eq!(env_json["appName"], "bucode OSS");
    assert_eq!(env_json["appHost"], "desktop");
    assert_eq!(env_json["uiKind"], 1);
    assert_eq!(env_json["remoteName"], "undef");
    assert_eq!(env_json["shell"], true);
    assert_eq!(env_json["telemetry"], false);
    assert_eq!(env_json["logLevel"], 3);
    assert_eq!(env_json["theme"], 1);
    assert_eq!(env_json["focused"], true);
    assert_eq!(env_json["trusted"], true);

    assert_eq!(
        wait_info_message(&mut h, timeout, "compat:l10n:"),
        "compat:l10n:Hi A B|Hi Z|X Y"
    );

    let open = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::OpenExternal { .. }))
        .expect("openExternal event");
    match open {
        ExtHostEvent::OpenExternal { request_id, uri } => {
            assert_eq!(uri, "https://example.com/docs");
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(
        wait_info_message(&mut h, timeout, "compat:external:"),
        "compat:external:true"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "compat:externalUri:"),
        "compat:externalUri:http://localhost:1234/a?b=c"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "compat:status:"),
        "compat:status:compat.lang:1"
    );

    // Language status items are rendered through the status-bar bridge.
    let status = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::StatusBar { id, text, visible, .. }
                if id.starts_with("langstatus.") && text == "Updated" && *visible)
        })
        .expect("updated language status item");
    match status {
        ExtHostEvent::StatusBar {
            text,
            tooltip,
            command,
            visible,
            alignment,
            severity,
            busy,
            ..
        } => {
            assert_eq!(text, "Updated");
            assert_eq!(tooltip.as_deref(), Some("Tooltip detail"));
            assert_eq!(command.as_deref(), Some("compat.noop"));
            assert!(visible);
            assert_eq!(alignment, 2);
            assert_eq!(severity, 1);
            assert!(busy);
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let disposed = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::StatusBar { id, visible, .. }
                if id.starts_with("langstatus.") && !*visible)
        })
        .expect("disposed language status item");
    assert!(matches!(disposed, ExtHostEvent::StatusBar { visible: false, .. }));

    let pick = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::UiRequest { kind, .. } if kind == "quickPick")
        })
        .unwrap_or_else(|| panic!("quickPick request; buffered: {:?}", h.events));
    match pick {
        ExtHostEvent::UiRequest { request_id, items, .. } => {
            assert_eq!(items.len(), 2);
            assert_eq!(items[1].label, "Two");
            assert!(h.host.send_ui_response(request_id, json!(1)));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(
        wait_info_message(&mut h, timeout, "compat:pick:"),
        "compat:pick:Two:1"
    );

    let input = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::UiRequest { kind, .. } if kind == "inputBox"))
        .expect("inputBox request");
    match input {
        ExtHostEvent::UiRequest { request_id, prompt, placeholder, password, .. } => {
            assert_eq!(prompt, "Type a value");
            assert_eq!(placeholder, "value");
            assert!(password);
            assert!(h.host.send_ui_response(request_id, json!("typed-value")));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    assert_eq!(
        wait_info_message(&mut h, timeout, "compat:input:"),
        "compat:input:typed-value:true"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "compat:done:"),
        "compat:done:ok"
    );

    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 88, .. })
        })
        .expect("command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }

    assert!(h.host.set_theme_kind("dark"));
    assert_eq!(
        wait_info_message(&mut h, timeout, "compat:theme:"),
        "compat:theme:2"
    );
    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn language_model_providers_streaming_tools_and_selectors_work() {
    let root = temp_root("lm-api");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let provider = r#"
const vscode = require('vscode');

exports.activate = function () {
  const provider = {
    onDidChangeLanguageModelChatInformation: function () {
      return { dispose() {} };
    },
    provideLanguageModelChatInformation: async function () {
      return [
        {
          id: 'alpha',
          name: 'Alpha Model',
          family: 'alpha',
          version: '1',
          maxInputTokens: 4096,
          maxOutputTokens: 1024,
          capabilities: { toolCalling: true }
        },
        {
          id: 'beta',
          name: 'Beta Model',
          family: 'beta',
          version: '2',
          maxInputTokens: 8192,
          maxOutputTokens: 2048,
          capabilities: {}
        }
      ];
    },
    provideLanguageModelChatResponse: async function (model, messages, options, progress) {
      if (model.id === 'beta') {
        throw new vscode.LanguageModelError('beta is blocked', 'Blocked');
      }
      const text = messages[messages.length - 1].content
        .map(function (part) { return part.value || ''; })
        .join('');
      if (text.indexOf('stream') >= 0) {
        progress.report(new vscode.LanguageModelTextPart('Hel'));
        progress.report(new vscode.LanguageModelTextPart('lo'));
        if (options.tools && options.tools.length > 0) {
          progress.report(new vscode.LanguageModelToolCallPart('call-1', 'acme_echo', { text: 'hi' }));
        }
        return;
      }
      progress.report(new vscode.LanguageModelTextPart('Echo:' + text));
    },
    provideTokenCount: async function (model, text) {
      if (typeof text === 'string') return text.length;
      return (text.content || []).map(function (part) { return part.value || ''; }).join('').length;
    }
  };
  vscode.lm.registerLanguageModelChatProvider('acme', provider);
  vscode.lm.registerTool('acme_echo', {
    async prepareInvocation(options) {
      return { invocationMessage: 'Echo ' + options.input.text };
    },
    async invoke(options) {
      return new vscode.LanguageModelToolResult([
        new vscode.LanguageModelTextPart('echo:' + options.input.text)
      ]);
    }
  });
};
"#;
    write_extension(
        &extensions_dir,
        "lm-provider",
        &json!({
            "name": "lm-provider",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": [],
            "contributes": {
                "languageModelChatProviders": [{
                    "vendor": "acme",
                    "displayName": "Acme Models"
                }],
                "languageModelTools": [{
                    "name": "acme_echo",
                    "tags": ["echo", "demo"],
                    "displayName": "Echo",
                    "modelDescription": "Echoes input text",
                    "inputSchema": {
                        "type": "object",
                        "properties": { "text": { "type": "string" } },
                        "required": ["text"]
                    }
                }]
            }
        }),
        "extension.js",
        provider,
    );

    let consumer = r#"
const vscode = require('vscode');

exports.activate = function (context) {
  const report = (tag, value) => vscode.window.showInformationMessage('lm:' + tag + ':' + value);
  context.subscriptions.push(vscode.commands.registerCommand('lm.run', async function () {
    const providerExt = vscode.extensions.getExtension('acme.lm-provider');
    const models = await vscode.lm.selectChatModels({ vendor: 'acme' });
    report('activated', providerExt.isActive);
    report('models', models.map(function (m) {
      return m.id + '/' + m.family + '/' + m.maxInputTokens + '/' + m.capabilities.toolCalling;
    }).join(','));
    const alpha = await vscode.lm.selectChatModels({ vendor: 'acme', family: 'alpha' });
    report('filtered', alpha.length + ':' + alpha[0].name);
    const msg = vscode.LanguageModelChatMessage.User('world');
    const response = await alpha[0].sendRequest([msg], {});
    let streamed = '';
    for await (const chunk of response.text) streamed += chunk;
    report('text', streamed);

    const tokens = await alpha[0].countTokens(msg);
    const rawTokens = await alpha[0].countTokens('abcd');
    report('tokens', tokens + ':' + rawTokens);

    const tools = vscode.lm.tools;
    report('tools', tools.map(function (t) {
      return t.name + '|' + t.description + '|' + t.tags.join('+') + '|' + t.inputSchema.type;
    }).join(','));

    const stream = await alpha[0].sendRequest([vscode.LanguageModelChatMessage.User('stream')], {
      tools: tools,
      toolMode: vscode.LanguageModelChatToolMode.Auto
    });
    const parts = [];
    for await (const part of stream.stream) {
      if (part instanceof vscode.LanguageModelTextPart) parts.push('t:' + part.value);
      else if (part instanceof vscode.LanguageModelToolCallPart) {
        parts.push('c:' + part.callId + ':' + part.name + ':' + part.input.text);
      }
    }
    report('stream', parts.join('|'));

    const result = await vscode.lm.invokeTool('acme_echo', { input: { text: 'hello' } });
    report('invoke', result.content.map(function (c) { return c.value; }).join(''));

    const beta = await vscode.lm.selectChatModels({ vendor: 'acme', family: 'beta' });
    try {
      const r = await beta[0].sendRequest([msg], {});
      for await (const _ of r.stream) {}
      report('error', 'none');
    } catch (err) {
      report('error', (err instanceof vscode.LanguageModelError ? 'lm' : 'other') + ':' + err.code + ':' + err.message);
    }

    const source = new vscode.CancellationTokenSource();
    source.cancel();
    try {
      await alpha[0].sendRequest([msg], {}, source.token);
      report('cancel', 'none');
    } catch (err) {
      report('cancel', err instanceof vscode.CancellationError ? 'ok' : 'other');
    }

    const access = context.languageModelAccessInformation;
    let accessChanges = 0;
    const accessSub = access.onDidChange(function () { accessChanges++; });
    report('access', access.canSendRequest(alpha[0]) + ':' + access.canSendRequest(undefined) + ':' + accessChanges);
    accessSub.dispose();
    report('done', 'ok');
  }));
};
"#;
    write_extension(
        &extensions_dir,
        "lm-consumer",
        &json!({
            "name": "lm-consumer",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": ["onCommand:lm.run"],
            "contributes": { "commands": [{ "command": "lm.run", "title": "LM Run" }] }
        }),
        "extension.js",
        consumer,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    assert!(h.host.execute_command("lm.run", 91));
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:activated:"),
        "lm:activated:true"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:models:"),
        "lm:models:alpha/alpha/4096/true,beta/beta/8192/undefined"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:filtered:"),
        "lm:filtered:1:Alpha Model"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:text:"),
        "lm:text:Echo:world"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:tokens:"),
        "lm:tokens:5:4"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:tools:"),
        "lm:tools:acme_echo|Echoes input text|echo+demo|object"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:stream:"),
        "lm:stream:t:Hel|t:lo|c:call-1:acme_echo:hi"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:invoke:"),
        "lm:invoke:echo:hello"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:error:"),
        "lm:error:lm:Blocked:beta is blocked"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:cancel:"),
        "lm:cancel:ok"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:access:"),
        "lm:access:true:undefined:0"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "lm:done:"),
        "lm:done:ok"
    );
    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 91, .. })
        })
        .expect("command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }
    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn builtin_local_language_model_provider_streams_and_calls_tools() {
    use std::io::{ErrorKind, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    /// Small local SSE server with non-blocking accept, read deadlines and an
    /// RAII stop flag so a test failure (or fewer requests than expected) can
    /// never strand the test thread in an unbounded `accept()`/`join()`.
    struct MockLlmServer {
        port: u16,
        stop: Arc<AtomicBool>,
        result: Receiver<Result<Vec<String>, String>>,
        thread: Option<std::thread::JoinHandle<()>>,
        expected: usize,
    }

    impl MockLlmServer {
        fn start(expected: usize) -> Self {
            const STOP_CHECK: Duration = Duration::from_millis(100);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = stop.clone();
            let (tx, rx) = channel();
            let thread = std::thread::spawn(move || {
                let run = || -> Result<Vec<String>, String> {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    let mut bodies = Vec::new();
                    while bodies.len() < expected {
                        if thread_stop.load(Ordering::SeqCst) {
                            return Err(format!(
                                "stopped after {} of {expected} request(s)",
                                bodies.len()
                            ));
                        }
                        if Instant::now() >= deadline {
                            return Err(format!(
                                "timed out after {} of {expected} request(s)",
                                bodies.len()
                            ));
                        }
                        let mut stream = match listener.accept() {
                            Ok((stream, _)) => stream,
                            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                                continue;
                            }
                            Err(error) => return Err(format!("accept failed: {error}")),
                        };
                        stream.set_nonblocking(false).map_err(|e| e.to_string())?;
                        stream
                            .set_read_timeout(Some(STOP_CHECK))
                            .map_err(|e| e.to_string())?;
                        let mut data = Vec::new();
                        let mut buf = [0u8; 4096];
                        let header_end = loop {
                            if thread_stop.load(Ordering::SeqCst) {
                                return Err("stopped while reading request headers".into());
                            }
                            match stream.read(&mut buf) {
                                Ok(0) => {
                                    return Err(
                                        "client closed before sending request headers".into()
                                    )
                                }
                                Ok(n) => {
                                    data.extend_from_slice(&buf[..n]);
                                    if let Some(pos) =
                                        data.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        break pos + 4;
                                    }
                                }
                                Err(error)
                                    if matches!(
                                        error.kind(),
                                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                                    ) =>
                                {
                                    if Instant::now() >= deadline {
                                        return Err(
                                            "timed out reading request headers".into()
                                        );
                                    }
                                }
                                Err(error) => {
                                    return Err(format!("read failed: {error}"));
                                }
                            }
                        };
                        let headers =
                            String::from_utf8_lossy(&data[..header_end]).to_string();
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                let lower = line.to_ascii_lowercase();
                                lower
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        while data.len() < header_end + content_length {
                            if thread_stop.load(Ordering::SeqCst) {
                                return Err("stopped while reading request body".into());
                            }
                            match stream.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => data.extend_from_slice(&buf[..n]),
                                Err(error)
                                    if matches!(
                                        error.kind(),
                                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                                    ) =>
                                {
                                    if Instant::now() >= deadline {
                                        return Err("timed out reading request body".into());
                                    }
                                }
                                Err(error) => {
                                    return Err(format!("read failed: {error}"));
                                }
                            }
                        }
                        let body =
                            String::from_utf8_lossy(&data[header_end..]).to_string();
                        let request_index = bodies.len();
                        bodies.push(body);
                        let sse = if request_index == 0 {
                            concat!(
                                "data: {\"choices\":[{\"delta\":{\"content\":\"Hi \"}}]}\n\n",
                                "data: {\"choices\":[{\"delta\":{\"content\":\"from local\"}}]}\n\n",
                                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"demo_tool\",\"arguments\":\"{\\\"x\\\":1}\"}}]}}]}\n\n",
                                "data: [DONE]\n\n"
                            )
                        } else {
                            concat!(
                                "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\n",
                                "data: [DONE]\n\n"
                            )
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        stream
                            .write_all(response.as_bytes())
                            .map_err(|e| format!("write failed: {e}"))?;
                        let _ = stream.flush();
                    }
                    Ok(bodies)
                };
                let _ = tx.send(run());
            });
            Self {
                port,
                stop,
                result: rx,
                thread: Some(thread),
                expected,
            }
        }

        fn wait_bodies(&mut self, timeout: Duration) -> Vec<String> {
            let result = self.result.recv_timeout(timeout).unwrap_or_else(|_| {
                panic!(
                    "timed out after {timeout:?} waiting for {} mock LLM request(s)",
                    self.expected
                )
            });
            let bodies = result.unwrap_or_else(|error| panic!("mock LLM server failed: {error}"));
            assert_eq!(
                bodies.len(),
                self.expected,
                "mock LLM server captured the wrong number of requests"
            );
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            self.stop.store(true, Ordering::SeqCst);
            bodies
        }
    }

    impl Drop for MockLlmServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    let mut server = MockLlmServer::start(2);
    let port = server.port;

    let root = temp_root("lm-local");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let main = r#"
const vscode = require('vscode');

exports.activate = function (context) {
  const report = (tag, value) => vscode.window.showInformationMessage('local-lm:' + tag + ':' + value);
  context.subscriptions.push(vscode.commands.registerCommand('local.run', async function () {
    const models = await vscode.lm.selectChatModels({ vendor: 'localmock' });
    report('models', models.map(function (m) { return m.id + '/' + m.detail + '/' + m.capabilities.toolCalling; }).join(','));
    const model = models[0];
    const response = await model.sendRequest(
      [vscode.LanguageModelChatMessage.User('hi local')],
      { tools: [{ name: 'demo_tool', description: 'Demo tool', inputSchema: { type: 'object' } }] }
    );
    let text = '';
    const calls = [];
    for await (const part of response.stream) {
      if (part instanceof vscode.LanguageModelTextPart) text += part.value;
      else if (part instanceof vscode.LanguageModelToolCallPart) {
        calls.push(part.callId + ':' + part.name + ':' + part.input.x);
      }
    }
    report('reply', text + '|' + calls.join(','));
    const follow = await model.sendRequest([
      vscode.LanguageModelChatMessage.User('hi local'),
      vscode.LanguageModelChatMessage.Assistant([
        new vscode.LanguageModelToolCallPart('call_1', 'demo_tool', { x: 1 })
      ]),
      vscode.LanguageModelChatMessage.User([
        new vscode.LanguageModelToolResultPart('call_1', [new vscode.LanguageModelTextPart('tool-out')])
      ])
    ], {});
    let followText = '';
    for await (const part of follow.text) followText += part;
    report('follow', followText);
    report('tokens', await model.countTokens('12345'));
    report('done', 'ok');
  }));
};
"#;
    write_extension(
        &extensions_dir,
        "local-consumer",
        &json!({
            "name": "local-consumer",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": ["onCommand:local.run"],
            "contributes": { "commands": [{ "command": "local.run", "title": "Local Run" }] }
        }),
        "extension.js",
        main,
    );
    let settings = json!({
        "bucode.lm.provider": "openai",
        "bucode.lm.baseUrl": format!("http://127.0.0.1:{port}/v1"),
        "bucode.lm.model": "mock-model",
        "bucode.lm.vendor": "localmock",
        "bucode.lm.maxInputTokens": 2048,
        "bucode.lm.maxOutputTokens": 512
    });
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        settings,
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    assert!(h.host.execute_command("local.run", 92));
    assert_eq!(
        wait_info_message(&mut h, timeout, "local-lm:models:"),
        "local-lm:models:mock-model/OpenAI-compatible/true"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "local-lm:reply:"),
        "local-lm:reply:Hi from local|call_1:demo_tool:1"
    );
    // "12345" is 5 characters, approximated at ceil(5 / 4) = 2 tokens.
    assert_eq!(
        wait_info_message(&mut h, timeout, "local-lm:follow:"),
        "local-lm:follow:done"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "local-lm:tokens:"),
        "local-lm:tokens:2"
    );
    assert_eq!(
        wait_info_message(&mut h, timeout, "local-lm:done:"),
        "local-lm:done:ok"
    );
    let result = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::CommandResult { request_id: 92, .. })
        })
        .expect("command result");
    match result {
        ExtHostEvent::CommandResult { ok, error, .. } => assert!(ok, "error: {error:?}"),
        other => unreachable!("unexpected: {other:?}"),
    }
    let bodies = server.wait_bodies(timeout);
    assert_eq!(bodies.len(), 2);
    let body = &bodies[0];
    assert!(body.contains("\"model\":\"mock-model\""), "body: {body}");
    assert!(body.contains("\"stream\":true"), "body: {body}");
    assert!(body.contains("\"role\":\"user\""), "body: {body}");
    assert!(body.contains("hi local"), "body: {body}");
    assert!(body.contains("demo_tool"), "body: {body}");
    let follow = &bodies[1];
    assert!(follow.contains("\"tool_calls\""), "body: {follow}");
    assert!(follow.contains("\"tool_call_id\":\"call_1\""), "body: {follow}");
    assert!(follow.contains("tool-out"), "body: {follow}");
    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chat_participants_stream_followups_history_and_errors() {
    let root = temp_root("chat");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  const participant = vscode.chat.createChatParticipant(
    'acme.chat-ext.assistant',
    async function (request, context, stream, token) {
      stream.markdown('A:');
      stream.progress('working');
      stream.anchor(vscode.Uri.file('/tmp/sample.txt'), 'Sample File');
      stream.reference(vscode.Uri.file('/tmp/ref.txt'));
      stream.button({ title: 'Run Thing', command: 'chat.cmd', arguments: [1, 'two'] });
      stream.filetree([{ name: 'src', children: [{ name: 'a.ts' }] }], vscode.Uri.file('/tmp'));
      stream.push(new vscode.ChatResponseMarkdownPart('B'));
      if (request.prompt === 'errorDetails') {
        return { errorDetails: { message: 'bad prompt' }, metadata: { code: 7 } };
      }
      if (request.prompt === 'throw') {
        throw new Error('kaboom');
      }
      if (request.prompt === 'cancel') {
        await new Promise(function (resolve) {
          const timer = setTimeout(resolve, 5000);
          token.onCancellationRequested(function () {
            clearTimeout(timer);
            resolve();
          });
        });
        stream.markdown('late');
        return { metadata: { late: true } };
      }
      stream.markdown(
        ': ' + context.history.length +
        ' cmd=' + (request.command || '') +
        ' prompt=' + request.prompt +
        ' model=' + request.model
      );
      return { metadata: { history: context.history.length, prompt: request.prompt } };
    }
  );
  participant.followupProvider = {
    provideFollowups(result) {
      return [{ prompt: 'second', label: 'Do Second', command: 'explain' }];
    }
  };
  return { participant };
};
"#;
    write_extension(
        &extensions_dir,
        "chat-ext",
        &json!({
            "name": "chat-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": [],
            "contributes": {
                "chatParticipants": [{
                    "id": "acme.chat-ext.assistant",
                    "name": "assistant",
                    "fullName": "Acme Assistant",
                    "description": "Chat fixture",
                    "isDefault": true,
                    "isSticky": true,
                    "locations": ["panel", "editor", " ", 42],
                    "modes": ["ask"],
                    "commands": [{
                        "name": "explain",
                        "title": "Explain",
                        "description": "Explain something"
                    }]
                }]
            }
        }),
        "extension.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, _) = h.wait_ready(timeout);
    let participant = &extensions[0].chat_participants[0];
    assert_eq!(participant.id, "acme.chat-ext.assistant");
    assert_eq!(participant.name, "assistant");
    assert_eq!(participant.full_name, "Acme Assistant");
    assert_eq!(participant.description, "Chat fixture");
    assert!(participant.is_sticky);
    assert!(participant.is_default);
    assert_eq!(participant.locations, vec!["panel", "editor"]);
    assert_eq!(participant.modes, vec!["ask"]);
    assert_eq!(participant.commands.len(), 1);
    assert_eq!(participant.commands[0].name, "explain");
    assert_eq!(participant.commands[0].title, "Explain");
    assert_eq!(
        participant.commands[0].description.as_deref(),
        Some("Explain something")
    );

    let wait_part = |h: &mut HostHarness, request_id: i64, kind: &str| {
        h.wait_for(timeout, |e| {
            matches!(
                e,
                ExtHostEvent::ChatPart { request_id: rid, part }
                    if *rid == request_id && part.kind == kind
            )
        })
        .unwrap_or_else(|| panic!("missing chat part {kind} for {request_id}; events: {:?}", h.events))
    };
    let wait_done = |h: &mut HostHarness, request_id: i64| {
        h.wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::ChatDone { request_id: rid, .. } if *rid == request_id)
        })
        .unwrap_or_else(|| panic!("missing chat done for {request_id}; events: {:?}", h.events))
    };

    // First request: lazy activation via chat participant contribution and all
    // response part shapes, followups, metadata, and empty history.
    assert!(h
        .host
        .send_chat_request(1, "acme.chat-ext.assistant", Some("explain"), "first"));
    match wait_part(&mut h, 1, "markdown") {
        ExtHostEvent::ChatPart { part, .. } => {
            assert_eq!(part.kind, "markdown");
            assert_eq!(part.text, "A:");
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    match wait_part(&mut h, 1, "progress") {
        ExtHostEvent::ChatPart { part, .. } => assert_eq!(part.text, "working"),
        other => unreachable!("unexpected: {other:?}"),
    }
    match wait_part(&mut h, 1, "anchor") {
        ExtHostEvent::ChatPart { part, .. } => {
            assert_eq!(part.text, "Sample File");
            assert!(part.uri.as_deref().unwrap_or("").ends_with("/tmp/sample.txt"));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    match wait_part(&mut h, 1, "reference") {
        ExtHostEvent::ChatPart { part, .. } => {
            assert!(part.uri.as_deref().unwrap_or("").ends_with("/tmp/ref.txt"));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    match wait_part(&mut h, 1, "button") {
        ExtHostEvent::ChatPart { part, .. } => {
            assert_eq!(part.command.as_deref(), Some("chat.cmd"));
            assert_eq!(part.text, "Run Thing");
            assert_eq!(part.args, vec![json!(1), json!("two")]);
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    match wait_part(&mut h, 1, "filetree") {
        ExtHostEvent::ChatPart { part, .. } => assert_eq!(part.text, "src\n  a.ts"),
        other => unreachable!("unexpected: {other:?}"),
    }
    // Two remaining markdown parts: pushed "B" and prompt-dependent text.
    let mut texts = Vec::new();
    for _ in 0..2 {
        match wait_part(&mut h, 1, "markdown") {
            ExtHostEvent::ChatPart { part, .. } => texts.push(part.text),
            other => unreachable!("unexpected: {other:?}"),
        }
    }
    assert_eq!(texts[0], "B");
    assert_eq!(
        texts[1],
        ": 0 cmd=explain prompt=first model=undefined"
    );
    let followups = h
        .wait_for(timeout, |e| {
            matches!(e, ExtHostEvent::ChatFollowups { request_id: 1, .. })
        })
        .expect("followups");
    match followups {
        ExtHostEvent::ChatFollowups { items, .. } => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].prompt, "second");
            assert_eq!(items[0].title, "Do Second");
            assert_eq!(items[0].command.as_deref(), Some("explain"));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    match wait_done(&mut h, 1) {
        ExtHostEvent::ChatDone {
            ok,
            error,
            cancelled,
            metadata,
            ..
        } => {
            assert!(ok, "error: {error:?}");
            assert_eq!(error, None);
            assert!(!cancelled);
            assert_eq!(metadata, json!({ "history": 0, "prompt": "first" }));
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    // Second request sees the first request/response pair in context.history.
    assert!(h
        .host
        .send_chat_request(2, "acme.chat-ext.assistant", None, "second"));
    let mut second_text = String::new();
    loop {
        let event = h
            .wait_for(timeout, |e| match e {
                ExtHostEvent::ChatPart {
                    request_id: 2,
                    part,
                } => part.kind == "markdown",
                ExtHostEvent::ChatDone { request_id: 2, .. } => true,
                _ => false,
            })
            .expect("second response event");
        match event {
            ExtHostEvent::ChatPart { part, .. } if part.text.starts_with(": ") => {
                second_text = part.text;
            }
            ExtHostEvent::ChatDone { ok, metadata, .. } => {
                assert!(ok);
                assert_eq!(metadata, json!({ "history": 2, "prompt": "second" }));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        second_text,
        ": 2 cmd= prompt=second model=undefined"
    );

    // errorDetails becomes a failed ChatDone carrying metadata.
    assert!(h
        .host
        .send_chat_request(3, "acme.chat-ext.assistant", None, "errorDetails"));
    match wait_done(&mut h, 3) {
        ExtHostEvent::ChatDone {
            ok,
            error,
            metadata,
            ..
        } => {
            assert!(!ok);
            assert_eq!(error.as_deref(), Some("bad prompt"));
            assert_eq!(metadata, json!({ "code": 7 }));
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    // Thrown handler errors become a failed ChatDone.
    assert!(h
        .host
        .send_chat_request(4, "acme.chat-ext.assistant", None, "throw"));
    match wait_done(&mut h, 4) {
        ExtHostEvent::ChatDone { ok, error, .. } => {
            assert!(!ok);
            assert!(error.as_deref().unwrap_or("").contains("kaboom"));
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    // Cancellation resolves immediately with cancelled:true and suppresses
    // late parts/done from the handler.
    assert!(h
        .host
        .send_chat_request(5, "acme.chat-ext.assistant", None, "cancel"));
    let _ = wait_part(&mut h, 5, "markdown");
    assert!(h.host.cancel_chat(5));
    match wait_done(&mut h, 5) {
        ExtHostEvent::ChatDone {
            ok,
            error,
            cancelled,
            ..
        } => {
            assert!(!ok);
            assert_eq!(error, None);
            assert!(cancelled);
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let late = h.wait_for(Duration::from_millis(200), |e| match e {
        ExtHostEvent::ChatPart { request_id, part } => {
            *request_id == 5 && part.text == "late"
        }
        ExtHostEvent::ChatDone { request_id, .. } => *request_id == 5,
        _ => false,
    });
    assert!(late.is_none(), "cancelled request emitted late event: {late:?}");

    // Unknown participant returns a clear error instead of hanging.
    assert!(h.host.send_chat_request(6, "no.such.participant", None, "hi"));
    match wait_done(&mut h, 6) {
        ExtHostEvent::ChatDone { ok, error, .. } => {
            assert!(!ok);
            assert!(error
                .as_deref()
                .unwrap_or("")
                .contains("no.such.participant"));
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

const TYPED_CHAT_EDIT_SOURCE: &str = r#"
const vscode = require('vscode');

function fileUri(root, rel) {
  return vscode.Uri.file(root + '/' + rel);
}

function partUriText(value) {
  return value && typeof value.toString === 'function' ? value.toString() : String(value);
}

function summarizeWorkspaceEntries(edit) {
  const entries = edit && typeof edit.entries === 'function' ? edit.entries() : [];
  return entries.map(function (entry) {
    return {
      uri: partUriText(entry.uri),
      startLine: entry.start.line,
      startCharacter: entry.start.character,
      endLine: entry.end.line,
      endCharacter: entry.end.character,
      text: entry.text,
    };
  });
}

function summarizeWorkspaceFileOps(edit) {
  const fileOps = edit && Array.isArray(edit._fileOps) ? edit._fileOps : [];
  return fileOps.map(function (op) {
    return {
      kind: op.kind,
      path: typeof op.path === 'string' ? op.path : null,
      oldPath: typeof op.oldPath === 'string' ? op.oldPath : null,
      newPath: typeof op.newPath === 'string' ? op.newPath : null,
      overwrite: op.overwrite === true,
      ignoreIfExists: op.ignoreIfExists === true,
      recursive: op.recursive === true,
      ignoreIfNotExists: op.ignoreIfNotExists === true,
    };
  });
}

function historyResponseReport(turn) {
  const response = turn && Array.isArray(turn.response) ? turn.response : [];
  return response.map(function (part) {
    if (part instanceof vscode.ChatResponseMarkdownPart) {
      const value =
        part.value && part.value.value !== undefined ? part.value.value : String(part.value);
      return { kind: 'markdown', value: value };
    }
    if (part instanceof vscode.ChatResponseTextEditPart) {
      const hidden = part._workspaceEdit;
      return {
        kind: 'textEdit',
        uri: partUriText(part.uri),
        isDone: part.isDone === true,
        hasWorkspaceEdit: hidden !== undefined,
        edits: (part.edits || []).map(function (edit) {
          return {
            startLine: edit.range.start.line,
            startCharacter: edit.range.start.character,
            endLine: edit.range.end.line,
            endCharacter: edit.range.end.character,
            newText: edit.newText,
          };
        }),
        workspace:
          hidden !== undefined
            ? {
                entries: summarizeWorkspaceEntries(hidden),
                fileOps: summarizeWorkspaceFileOps(hidden),
              }
            : null,
      };
    }
    if (part instanceof vscode.ChatResponseWorkspaceEditPart) {
      return {
        kind: 'workspaceEdit',
        hasEdit: Boolean(part.edit),
        editsCount: (part.edits || []).length,
        entries: summarizeWorkspaceEntries(part.edit),
        fileOps: summarizeWorkspaceFileOps(part.edit),
      };
    }
    return {
      kind: 'other',
      name: part && part.constructor ? part.constructor.name : typeof part,
    };
  });
}

exports.activate = function () {
  const participant = vscode.chat.createChatParticipant(
    'acme.chat-edit.assistant',
    async function (request, context, stream, token) {
      const root = vscode.workspace.workspaceFolders[0].uri.fsPath;
      if (request.prompt === 'stream') {
        const libUri = fileUri(root, 'src/lib.rs');
        stream.markdown('before');
        stream.push(
          new vscode.ChatResponseTextEditPart(libUri, [
            new vscode.TextEdit(new vscode.Range(2, 4, 2, 9), 'hello'),
          ])
        );
        stream.textEdit(libUri, true);
        stream.push(new vscode.ChatResponseTextEditPart(libUri, true));

        const workspaceEdit = new vscode.WorkspaceEdit();
        workspaceEdit.replace(
          fileUri(root, 'src/a.ts'),
          new vscode.Range(1, 2, 1, 6),
          'alpha'
        );
        workspaceEdit.replace(
          fileUri(root, 'src/b.ts'),
          new vscode.Range(4, 0, 4, 3),
          'beta'
        );
        workspaceEdit.createFile(fileUri(root, 'src/new.ts'), {
          overwrite: true,
          ignoreIfExists: false,
        });
        workspaceEdit.deleteFile(fileUri(root, 'src/old.ts'), {
          recursive: true,
          ignoreIfNotExists: true,
        });
        workspaceEdit.renameFile(fileUri(root, 'src/a.ts'), fileUri(root, 'src/c.ts'), {
          overwrite: false,
          ignoreIfExists: true,
        });
        stream.push(new vscode.ChatResponseWorkspaceEditPart(workspaceEdit));
        stream.markdown('after');
        return { metadata: { mode: 'stream' } };
      }
      if (request.prompt === 'history') {
        const prior = context.history;
        const requestTurn = prior.length >= 2 ? prior[prior.length - 2] : undefined;
        const responseTurn = prior.length >= 2 ? prior[prior.length - 1] : undefined;
        const report = {
          historyLength: prior.length,
          requestClass:
            requestTurn && requestTurn.constructor ? requestTurn.constructor.name : null,
          responseClass:
            responseTurn && responseTurn.constructor ? responseTurn.constructor.name : null,
          requestPrompt: requestTurn ? requestTurn.prompt : null,
          parts: historyResponseReport(responseTurn),
        };
        stream.markdown('HISTORY:' + JSON.stringify(report));
        return { metadata: { mode: 'history', historyLength: report.historyLength } };
      }
      if (request.prompt === 'bounds') {
        const companion = function () {
          const edit = new vscode.WorkspaceEdit();
          edit.replace(
            fileUri(root, 'bounds/companion-valid.ts'),
            new vscode.Range(0, 0, 0, 1),
            'ok'
          );
          return edit;
        };
        const longPath = root + '/bounds/' + 'p'.repeat(4096);
        stream.markdown('start');

        const tooManyEdits = [];
        for (let i = 0; i < 65; i++) {
          tooManyEdits.push(new vscode.TextEdit(new vscode.Range(i, 0, i, 1), 'e'));
        }
        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'bounds/many.rs'), tooManyEdits)
        );
        stream.markdown('drop:too-many-edits');

        const tooManyOps = new vscode.WorkspaceEdit();
        tooManyOps.replace(fileUri(root, 'bounds/ops.rs'), new vscode.Range(0, 0, 0, 1), 'x');
        for (let i = 0; i < 17; i++) {
          tooManyOps.createFile(fileUri(root, 'bounds/op' + i + '.ts'));
        }
        stream.push(new vscode.ChatResponseWorkspaceEditPart(tooManyOps));
        stream.markdown('drop:too-many-file-ops');

        const oversized = [
          new vscode.TextEdit(new vscode.Range(0, 0, 0, 1), 'a'.repeat(33000)),
          new vscode.TextEdit(new vscode.Range(1, 0, 1, 1), 'b'.repeat(33000)),
        ];
        stream.push(new vscode.ChatResponseTextEditPart(fileUri(root, 'bounds/big.txt'), oversized));
        stream.markdown('drop:oversized-text');

        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'bounds/multibyte.txt'), [
            new vscode.TextEdit(
              new vscode.Range(0, 0, 0, 1),
              '\u00e9'.repeat(32768) + 'a'
            ),
          ])
        );
        stream.markdown('drop:oversized-text-multibyte');

        const untitled = vscode.Uri.parse('untitled:/scratch.txt');
        stream.push(
          new vscode.ChatResponseTextEditPart(untitled, [
            new vscode.TextEdit(new vscode.Range(0, 0, 0, 1), 'x'),
          ])
        );
        stream.markdown('drop:nonfile-textedit');

        const badTarget = new vscode.WorkspaceEdit();
        badTarget.replace(fileUri(root, 'bounds/valid.ts'), new vscode.Range(0, 0, 0, 1), 'ok');
        badTarget.replace(
          vscode.Uri.parse('http://example.com/remote.ts'),
          new vscode.Range(0, 0, 0, 1),
          'bad'
        );
        stream.push(new vscode.ChatResponseWorkspaceEditPart(badTarget));
        stream.markdown('drop:nonfile-workspace-target');

        const badOp = new vscode.WorkspaceEdit();
        badOp.replace(fileUri(root, 'bounds/valid2.ts'), new vscode.Range(0, 0, 0, 1), 'ok');
        badOp.createFile(vscode.Uri.parse('untitled:/new.txt'));
        stream.push(new vscode.ChatResponseWorkspaceEditPart(badOp));
        stream.markdown('drop:nonfile-file-op');

        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'bounds/reversed.ts'), [
            {
              range: { start: { line: 2, character: 4 }, end: { line: 1, character: 0 } },
              newText: 'x',
            },
          ])
        );
        stream.markdown('drop:reversed-range');

        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'bounds/reversed-same-line.ts'), [
            {
              range: { start: { line: 1, character: 5 }, end: { line: 1, character: 2 } },
              newText: 'x',
            },
          ])
        );
        stream.markdown('drop:reversed-same-line-range');

        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'bounds/negative.ts'), [
            {
              range: { start: { line: 0, character: -1 }, end: { line: 0, character: 1 } },
              newText: 'x',
            },
          ])
        );
        stream.markdown('drop:negative-range');

        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'bounds/negative-line.ts'), [
            {
              range: { start: { line: -1, character: 0 }, end: { line: 0, character: 1 } },
              newText: 'x',
            },
          ])
        );
        stream.markdown('drop:negative-start-line');

        // Path is 4090 ASCII bytes (within the 4 KiB path cap) but the
        // generated file:// URI is 4097 bytes, over the 4 KiB URI cap.
        const uriCapPath = root + '/' + 'u'.repeat(4090 - root.length - 1);
        stream.push(
          new vscode.ChatResponseTextEditPart(vscode.Uri.file(uriCapPath), [
            new vscode.TextEdit(new vscode.Range(0, 0, 0, 1), 'x'),
          ])
        );
        stream.markdown('drop:oversized-textedit-uri');

        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'bounds/long-entry.rs'), [
            {
              path: longPath,
              range: { start: { line: 0, character: 0 }, end: { line: 0, character: 1 } },
              newText: 'x',
            },
          ])
        );
        stream.markdown('drop:oversized-textedit-path');

        const longEditTarget = companion();
        longEditTarget.replace(vscode.Uri.file(longPath), new vscode.Range(0, 0, 0, 1), 'bad');
        stream.push(new vscode.ChatResponseWorkspaceEditPart(longEditTarget));
        stream.markdown('drop:oversized-workspaceedit-path');

        const longCreate = companion();
        longCreate.createFile(vscode.Uri.file(longPath));
        stream.push(new vscode.ChatResponseWorkspaceEditPart(longCreate));
        stream.markdown('drop:oversized-file-op-create');

        const longDelete = companion();
        longDelete.deleteFile(vscode.Uri.file(longPath));
        stream.push(new vscode.ChatResponseWorkspaceEditPart(longDelete));
        stream.markdown('drop:oversized-file-op-delete');

        const longRenameOld = companion();
        longRenameOld.renameFile(
          vscode.Uri.file(longPath),
          fileUri(root, 'bounds/rename-target.ts')
        );
        stream.push(new vscode.ChatResponseWorkspaceEditPart(longRenameOld));
        stream.markdown('drop:oversized-file-op-rename-old');

        const longRenameNew = companion();
        longRenameNew.renameFile(
          fileUri(root, 'bounds/rename-source.ts'),
          vscode.Uri.file(longPath)
        );
        stream.push(new vscode.ChatResponseWorkspaceEditPart(longRenameNew));
        stream.markdown('drop:oversized-file-op-rename-new');

        stream.push(
          new vscode.ChatResponseTextEditPart('relative/uri.rs', [
            new vscode.TextEdit(new vscode.Range(0, 0, 0, 1), 'x'),
          ])
        );
        stream.markdown('drop:relative-textedit-uri');

        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'bounds/relative-entry.rs'), [
            {
              path: 'relative/override.rs',
              range: { start: { line: 0, character: 0 }, end: { line: 0, character: 1 } },
              newText: 'x',
            },
          ])
        );
        stream.markdown('drop:relative-textedit-path');

        const relativeWorkspaceTarget = companion();
        relativeWorkspaceTarget.replace(
          'relative/target.ts',
          new vscode.Range(0, 0, 0, 1),
          'bad'
        );
        stream.push(new vscode.ChatResponseWorkspaceEditPart(relativeWorkspaceTarget));
        stream.markdown('drop:relative-workspaceedit-target');

        const relativeCreate = companion();
        relativeCreate.createFile('relative/new.ts');
        stream.push(new vscode.ChatResponseWorkspaceEditPart(relativeCreate));
        stream.markdown('drop:relative-file-op-create');

        const relativeDelete = companion();
        relativeDelete.deleteFile('relative/old.ts');
        stream.push(new vscode.ChatResponseWorkspaceEditPart(relativeDelete));
        stream.markdown('drop:relative-file-op-delete');

        const relativeRenameOld = companion();
        relativeRenameOld.renameFile('relative/old.ts', fileUri(root, 'bounds/renamed.ts'));
        stream.push(new vscode.ChatResponseWorkspaceEditPart(relativeRenameOld));
        stream.markdown('drop:relative-file-op-rename-old');

        const relativeRenameNew = companion();
        relativeRenameNew.renameFile(fileUri(root, 'bounds/rename-source.ts'), 'relative/new.ts');
        stream.push(new vscode.ChatResponseWorkspaceEditPart(relativeRenameNew));
        stream.markdown('drop:relative-file-op-rename-new');

        const unknownKind = companion();
        unknownKind._fileOps.push({ kind: 'move', path: root + '/bounds/moved.ts' });
        stream.push(new vscode.ChatResponseWorkspaceEditPart(unknownKind));
        stream.markdown('drop:unknown-file-op-kind');

        stream.markdown('end');
        return { metadata: { mode: 'bounds' } };
      }
      if (request.prompt === 'workspace-text-edit') {
        stream.markdown('ws-before');
        const edit = new vscode.WorkspaceEdit();
        edit.replace(fileUri(root, 'src/main.ts'), new vscode.Range(3, 2, 3, 7), 'main-edit');
        edit.replace(fileUri(root, 'src/other.ts'), new vscode.Range(7, 0, 7, 4), 'other-edit');
        edit.createFile(fileUri(root, 'src/created.ts'), {
          overwrite: true,
          ignoreIfExists: false,
        });
        edit.deleteFile(fileUri(root, 'src/removed.ts'), {
          recursive: false,
          ignoreIfNotExists: true,
        });
        edit.renameFile(fileUri(root, 'src/main.ts'), fileUri(root, 'src/renamed.ts'), {
          overwrite: true,
          ignoreIfExists: true,
        });
        stream.push(new vscode.ChatResponseTextEditPart(fileUri(root, 'src/main.ts'), edit));
        stream.markdown('ws-after');
        return { metadata: { mode: 'workspace-text-edit' } };
      }
      if (request.prompt === 'limits') {
        stream.markdown('limits-start');

        const maxEdits = [];
        for (let i = 0; i < 64; i++) {
          maxEdits.push(new vscode.TextEdit(new vscode.Range(i, 0, i, 1), 'e' + i));
        }
        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'limits/max-edits.rs'), maxEdits)
        );
        stream.markdown('after-max-edits');

        const maxOps = new vscode.WorkspaceEdit();
        for (let i = 0; i < 16; i++) {
          maxOps.createFile(fileUri(root, 'limits/op' + i + '.ts'), {
            overwrite: i % 2 === 0,
            ignoreIfExists: i % 3 === 0,
          });
        }
        stream.push(new vscode.ChatResponseWorkspaceEditPart(maxOps));
        stream.markdown('after-max-ops');

        stream.push(
          new vscode.ChatResponseTextEditPart(fileUri(root, 'limits/max-text.txt'), [
            new vscode.TextEdit(
              new vscode.Range(0, 0, 0, 1),
              '\u00e9'.repeat(32768)
            ),
          ])
        );
        stream.markdown('after-max-text');

        stream.textEdit(fileUri(root, 'limits/direct-text.rs'), [
          new vscode.TextEdit(new vscode.Range(3, 1, 3, 4), 'one'),
          new vscode.TextEdit(new vscode.Range(5, 0, 5, 2), 'two'),
        ]);
        stream.markdown('after-direct-text');

        const directWorkspace = new vscode.WorkspaceEdit();
        directWorkspace.replace(
          fileUri(root, 'limits/direct-ws-a.ts'),
          new vscode.Range(0, 1, 0, 2),
          'A'
        );
        directWorkspace.deleteFile(fileUri(root, 'limits/direct-ws-old.ts'), {
          recursive: true,
          ignoreIfNotExists: false,
        });
        stream.workspaceEdit(directWorkspace);
        stream.markdown('after-direct-ws');

        stream.push(new vscode.ChatResponseTextEditPart(fileUri(root, 'limits/empty.rs'), []));
        stream.push(new vscode.ChatResponseWorkspaceEditPart(new vscode.WorkspaceEdit()));
        stream.textEdit(fileUri(root, 'limits/empty-direct.rs'), []);
        stream.markdown('after-empty');

        stream.markdown('limits-end');
        return { metadata: { mode: 'limits' } };
      }
      return { metadata: { mode: 'unknown' } };
    }
  );
  return { participant };
};
"#;

fn write_typed_chat_edit_fixture(extensions_dir: &Path) {
    write_extension(
        extensions_dir,
        "chat-edit-ext",
        &json!({
            "name": "chat-edit-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": [],
            "contributes": {
                "chatParticipants": [{
                    "id": "acme.chat-edit.assistant",
                    "name": "edit-assistant",
                    "fullName": "Acme Edit Assistant",
                    "description": "Typed chat edit fixture",
                    "isDefault": true,
                    "locations": ["panel"],
                    "modes": ["ask"]
                }]
            }
        }),
        "extension.js",
        TYPED_CHAT_EDIT_SOURCE,
    );
}

fn chat_edit_uri(workspace: &Path, rel: &str) -> String {
    format!("file://{}", workspace.join(rel).display())
}

fn send_and_collect_chat(
    h: &mut HostHarness,
    timeout: Duration,
    request_id: i64,
    prompt: &str,
) -> (Vec<ExtChatPart>, Value) {
    assert!(h.host.send_chat_request(
        request_id,
        "acme.chat-edit.assistant",
        None,
        prompt
    ));
    let mut parts = Vec::new();
    loop {
        let event = h
            .wait_for(timeout, |e| match e {
                ExtHostEvent::ChatPart { request_id: rid, .. } => *rid == request_id,
                ExtHostEvent::ChatDone { request_id: rid, .. } => *rid == request_id,
                _ => false,
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing chat event for request {request_id}; buffered events: {:?}",
                    h.events
                )
            });
        match event {
            ExtHostEvent::ChatPart { part, .. } => parts.push(part),
            ExtHostEvent::ChatDone {
                ok,
                error,
                cancelled,
                metadata,
                ..
            } => {
                assert!(ok, "chat request {request_id} failed: {error:?}");
                assert_eq!(error, None);
                assert!(!cancelled);
                return (parts, metadata);
            }
            other => unreachable!("unexpected event: {other:?}"),
        }
    }
}

#[test]
fn chat_participant_streams_typed_edit_parts_and_history() {
    let root = temp_root("chat-edits");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write_typed_chat_edit_fixture(&extensions_dir);

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);

    let (parts, metadata) = send_and_collect_chat(&mut h, timeout, 1, "stream");
    assert_eq!(metadata, json!({ "mode": "stream" }));
    for part in &parts {
        assert_ne!(
            part.kind, "progress",
            "typed edits must not synthesize progress placeholders: {parts:?}"
        );
    }
    assert_eq!(parts.len(), 4, "unexpected chat parts: {parts:?}");

    let lib_path = workspace.join("src/lib.rs");
    let lib_uri = chat_edit_uri(&workspace, "src/lib.rs");
    assert_eq!(parts[0].kind, "markdown");
    assert_eq!(parts[0].text, "before");
    assert_eq!(parts[1].kind, "textEdit");
    assert_eq!(parts[1].uri.as_deref(), Some(lib_uri.as_str()));
    assert!(!parts[1].is_done);
    assert_eq!(
        parts[1].edits,
        vec![ExtWorkspaceTextEdit {
            path: lib_path.clone(),
            start: ExtPosition::new(2, 4),
            end: ExtPosition::new(2, 9),
            text: "hello".to_string(),
        }]
    );
    assert!(parts[1].file_operations.is_empty());

    assert_eq!(parts[2].kind, "workspaceEdit");
    assert_eq!(parts[2].uri, None);
    assert!(!parts[2].is_done);
    assert_eq!(
        parts[2].edits,
        vec![
            ExtWorkspaceTextEdit {
                path: workspace.join("src/a.ts"),
                start: ExtPosition::new(1, 2),
                end: ExtPosition::new(1, 6),
                text: "alpha".to_string(),
            },
            ExtWorkspaceTextEdit {
                path: workspace.join("src/b.ts"),
                start: ExtPosition::new(4, 0),
                end: ExtPosition::new(4, 3),
                text: "beta".to_string(),
            },
        ]
    );
    assert_eq!(
        parts[2].file_operations,
        vec![
            ExtFileOperation::Create {
                path: workspace.join("src/new.ts"),
                overwrite: true,
                ignore_if_exists: false,
            },
            ExtFileOperation::Delete {
                path: workspace.join("src/old.ts"),
                recursive: true,
                ignore_if_not_exists: true,
            },
            ExtFileOperation::Rename {
                old_path: workspace.join("src/a.ts"),
                new_path: workspace.join("src/c.ts"),
                overwrite: false,
                ignore_if_exists: true,
            },
        ]
    );
    assert_eq!(parts[3].kind, "markdown");
    assert_eq!(parts[3].text, "after");

    // Follow-up sees the reconstructed typed parts in context.history.
    let (history_parts, history_metadata) =
        send_and_collect_chat(&mut h, timeout, 2, "history");
    assert_eq!(
        history_metadata,
        json!({ "mode": "history", "historyLength": 2 })
    );
    assert_eq!(history_parts.len(), 1, "parts: {history_parts:?}");
    assert_eq!(history_parts[0].kind, "markdown");
    let report_text = history_parts[0]
        .text
        .strip_prefix("HISTORY:")
        .unwrap_or_else(|| panic!("missing HISTORY report: {}", history_parts[0].text));
    let report: Value = serde_json::from_str(report_text).expect("history report JSON");
    let a_uri = chat_edit_uri(&workspace, "src/a.ts");
    let b_uri = chat_edit_uri(&workspace, "src/b.ts");
    assert_eq!(
        report,
        json!({
            "historyLength": 2,
            "requestClass": "ChatRequestTurn",
            "responseClass": "ChatResponseTurn",
            "requestPrompt": "stream",
            "parts": [
                { "kind": "markdown", "value": "before" },
                {
                    "kind": "textEdit",
                    "uri": lib_uri,
                    "isDone": false,
                    "hasWorkspaceEdit": false,
                    "edits": [{
                        "startLine": 2,
                        "startCharacter": 4,
                        "endLine": 2,
                        "endCharacter": 9,
                        "newText": "hello"
                    }],
                    "workspace": null
                },
                {
                    "kind": "workspaceEdit",
                    "hasEdit": true,
                    "editsCount": 2,
                    "entries": [
                        {
                            "uri": a_uri,
                            "startLine": 1,
                            "startCharacter": 2,
                            "endLine": 1,
                            "endCharacter": 6,
                            "text": "alpha"
                        },
                        {
                            "uri": b_uri,
                            "startLine": 4,
                            "startCharacter": 0,
                            "endLine": 4,
                            "endCharacter": 3,
                            "text": "beta"
                        }
                    ],
                    "fileOps": [
                        {
                            "kind": "create",
                            "path": workspace.join("src/new.ts").display().to_string(),
                            "oldPath": null,
                            "newPath": null,
                            "overwrite": true,
                            "ignoreIfExists": false,
                            "recursive": false,
                            "ignoreIfNotExists": false
                        },
                        {
                            "kind": "delete",
                            "path": workspace.join("src/old.ts").display().to_string(),
                            "oldPath": null,
                            "newPath": null,
                            "overwrite": false,
                            "ignoreIfExists": false,
                            "recursive": true,
                            "ignoreIfNotExists": true
                        },
                        {
                            "kind": "rename",
                            "path": null,
                            "oldPath": workspace.join("src/a.ts").display().to_string(),
                            "newPath": workspace.join("src/c.ts").display().to_string(),
                            "overwrite": false,
                            "ignoreIfExists": true,
                            "recursive": false,
                            "ignoreIfNotExists": false
                        }
                    ]
                },
                { "kind": "markdown", "value": "after" }
            ]
        })
    );

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chat_participant_drops_invalid_and_oversized_edit_parts() {
    let root = temp_root("chat-edit-bounds");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write_typed_chat_edit_fixture(&extensions_dir);

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);

    let (parts, metadata) = send_and_collect_chat(&mut h, timeout, 1, "bounds");
    assert_eq!(metadata, json!({ "mode": "bounds" }));
    assert!(
        parts.iter().all(|part| part.kind == "markdown"),
        "invalid or oversized edits leaked a typed chat part: {parts:?}"
    );
    let expected_markdown = vec![
        "start",
        "drop:too-many-edits",
        "drop:too-many-file-ops",
        "drop:oversized-text",
        "drop:oversized-text-multibyte",
        "drop:nonfile-textedit",
        "drop:nonfile-workspace-target",
        "drop:nonfile-file-op",
        "drop:reversed-range",
        "drop:reversed-same-line-range",
        "drop:negative-range",
        "drop:negative-start-line",
        "drop:oversized-textedit-uri",
        "drop:oversized-textedit-path",
        "drop:oversized-workspaceedit-path",
        "drop:oversized-file-op-create",
        "drop:oversized-file-op-delete",
        "drop:oversized-file-op-rename-old",
        "drop:oversized-file-op-rename-new",
        "drop:relative-textedit-uri",
        "drop:relative-textedit-path",
        "drop:relative-workspaceedit-target",
        "drop:relative-file-op-create",
        "drop:relative-file-op-delete",
        "drop:relative-file-op-rename-old",
        "drop:relative-file-op-rename-new",
        "drop:unknown-file-op-kind",
        "end",
    ];
    let texts: Vec<&str> = parts.iter().map(|part| part.text.as_str()).collect();
    assert_eq!(texts, expected_markdown, "unexpected chat parts: {parts:?}");

    // Dropped parts must not reappear when the response is reconstructed into
    // history for a follow-up request.
    let (history_parts, history_metadata) =
        send_and_collect_chat(&mut h, timeout, 2, "history");
    assert_eq!(
        history_metadata,
        json!({ "mode": "history", "historyLength": 2 })
    );
    assert_eq!(history_parts.len(), 1, "parts: {history_parts:?}");
    assert_eq!(history_parts[0].kind, "markdown");
    let report_text = history_parts[0]
        .text
        .strip_prefix("HISTORY:")
        .unwrap_or_else(|| panic!("missing HISTORY report: {}", history_parts[0].text));
    let report: Value = serde_json::from_str(report_text).expect("history report JSON");
    let expected_parts: Vec<Value> = expected_markdown
        .iter()
        .map(|text| json!({ "kind": "markdown", "value": text }))
        .collect();
    assert_eq!(
        report,
        json!({
            "historyLength": 2,
            "requestClass": "ChatRequestTurn",
            "responseClass": "ChatResponseTurn",
            "requestPrompt": "bounds",
            "parts": expected_parts,
        })
    );

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chat_participant_handles_edit_limits_variants_and_workspace_history() {
    let root = temp_root("chat-edit-limits");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write_typed_chat_edit_fixture(&extensions_dir);

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);

    // Exactly-at-limit parts are accepted whole; empty non-isDone parts and
    // direct stream.textEdit/stream.workspaceEdit calls behave as expected.
    let (limit_parts, limit_metadata) = send_and_collect_chat(&mut h, timeout, 1, "limits");
    assert_eq!(limit_metadata, json!({ "mode": "limits" }));
    assert_eq!(limit_parts.len(), 13, "unexpected parts: {limit_parts:?}");
    let kinds: Vec<&str> = limit_parts
        .iter()
        .map(|part| part.kind.as_str())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "markdown",
            "textEdit",
            "markdown",
            "workspaceEdit",
            "markdown",
            "textEdit",
            "markdown",
            "textEdit",
            "markdown",
            "workspaceEdit",
            "markdown",
            "markdown",
            "markdown",
        ],
        "unexpected chat parts: {limit_parts:?}"
    );
    for (index, text) in [
        (0, "limits-start"),
        (2, "after-max-edits"),
        (4, "after-max-ops"),
        (6, "after-max-text"),
        (8, "after-direct-text"),
        (10, "after-direct-ws"),
        (11, "after-empty"),
        (12, "limits-end"),
    ] {
        assert_eq!(limit_parts[index].kind, "markdown");
        assert_eq!(limit_parts[index].text, text);
    }

    let max_edits_path = workspace.join("limits/max-edits.rs");
    let max_edits_uri = chat_edit_uri(&workspace, "limits/max-edits.rs");
    assert_eq!(limit_parts[1].kind, "textEdit");
    assert_eq!(limit_parts[1].uri.as_deref(), Some(max_edits_uri.as_str()));
    assert!(!limit_parts[1].is_done);
    assert!(limit_parts[1].file_operations.is_empty());
    let expected_max_edits: Vec<ExtWorkspaceTextEdit> = (0..64u32)
        .map(|i| ExtWorkspaceTextEdit {
            path: max_edits_path.clone(),
            start: ExtPosition::new(i, 0),
            end: ExtPosition::new(i, 1),
            text: format!("e{i}"),
        })
        .collect();
    assert_eq!(limit_parts[1].edits, expected_max_edits);

    assert_eq!(limit_parts[3].kind, "workspaceEdit");
    assert_eq!(limit_parts[3].uri, None);
    assert!(limit_parts[3].edits.is_empty());
    let expected_max_ops: Vec<ExtFileOperation> = (0..16u32)
        .map(|i| ExtFileOperation::Create {
            path: workspace.join(format!("limits/op{i}.ts")),
            overwrite: i % 2 == 0,
            ignore_if_exists: i % 3 == 0,
        })
        .collect();
    assert_eq!(limit_parts[3].file_operations, expected_max_ops);

    let max_text_uri = chat_edit_uri(&workspace, "limits/max-text.txt");
    let expected_max_text = "\u{e9}".repeat(32768);
    assert_eq!(expected_max_text.len(), 65536);
    assert_eq!(limit_parts[5].kind, "textEdit");
    assert_eq!(limit_parts[5].uri.as_deref(), Some(max_text_uri.as_str()));
    assert_eq!(
        limit_parts[5].edits,
        vec![ExtWorkspaceTextEdit {
            path: workspace.join("limits/max-text.txt"),
            start: ExtPosition::new(0, 0),
            end: ExtPosition::new(0, 1),
            text: expected_max_text,
        }]
    );
    assert!(limit_parts[5].file_operations.is_empty());

    let direct_text_uri = chat_edit_uri(&workspace, "limits/direct-text.rs");
    assert_eq!(limit_parts[7].kind, "textEdit");
    assert_eq!(
        limit_parts[7].uri.as_deref(),
        Some(direct_text_uri.as_str())
    );
    assert_eq!(
        limit_parts[7].edits,
        vec![
            ExtWorkspaceTextEdit {
                path: workspace.join("limits/direct-text.rs"),
                start: ExtPosition::new(3, 1),
                end: ExtPosition::new(3, 4),
                text: "one".to_string(),
            },
            ExtWorkspaceTextEdit {
                path: workspace.join("limits/direct-text.rs"),
                start: ExtPosition::new(5, 0),
                end: ExtPosition::new(5, 2),
                text: "two".to_string(),
            },
        ]
    );
    assert!(limit_parts[7].file_operations.is_empty());

    assert_eq!(limit_parts[9].kind, "workspaceEdit");
    assert_eq!(limit_parts[9].uri, None);
    assert_eq!(
        limit_parts[9].edits,
        vec![ExtWorkspaceTextEdit {
            path: workspace.join("limits/direct-ws-a.ts"),
            start: ExtPosition::new(0, 1),
            end: ExtPosition::new(0, 2),
            text: "A".to_string(),
        }]
    );
    assert_eq!(
        limit_parts[9].file_operations,
        vec![ExtFileOperation::Delete {
            path: workspace.join("limits/direct-ws-old.ts"),
            recursive: true,
            ignore_if_not_exists: false,
        }]
    );

    // ChatResponseTextEditPart constructed from a WorkspaceEdit with multiple
    // target files and file operations streams all of them as one textEdit.
    let (ws_parts, ws_metadata) =
        send_and_collect_chat(&mut h, timeout, 2, "workspace-text-edit");
    assert_eq!(ws_metadata, json!({ "mode": "workspace-text-edit" }));
    assert_eq!(ws_parts.len(), 3, "unexpected parts: {ws_parts:?}");
    assert_eq!(ws_parts[0].kind, "markdown");
    assert_eq!(ws_parts[0].text, "ws-before");
    let main_uri = chat_edit_uri(&workspace, "src/main.ts");
    let other_uri = chat_edit_uri(&workspace, "src/other.ts");
    assert_eq!(ws_parts[1].kind, "textEdit");
    assert_eq!(ws_parts[1].uri.as_deref(), Some(main_uri.as_str()));
    assert!(!ws_parts[1].is_done);
    assert_eq!(
        ws_parts[1].edits,
        vec![
            ExtWorkspaceTextEdit {
                path: workspace.join("src/main.ts"),
                start: ExtPosition::new(3, 2),
                end: ExtPosition::new(3, 7),
                text: "main-edit".to_string(),
            },
            ExtWorkspaceTextEdit {
                path: workspace.join("src/other.ts"),
                start: ExtPosition::new(7, 0),
                end: ExtPosition::new(7, 4),
                text: "other-edit".to_string(),
            },
        ]
    );
    assert_eq!(
        ws_parts[1].file_operations,
        vec![
            ExtFileOperation::Create {
                path: workspace.join("src/created.ts"),
                overwrite: true,
                ignore_if_exists: false,
            },
            ExtFileOperation::Delete {
                path: workspace.join("src/removed.ts"),
                recursive: false,
                ignore_if_not_exists: true,
            },
            ExtFileOperation::Rename {
                old_path: workspace.join("src/main.ts"),
                new_path: workspace.join("src/renamed.ts"),
                overwrite: true,
                ignore_if_exists: true,
            },
        ]
    );
    assert_eq!(ws_parts[2].kind, "markdown");
    assert_eq!(ws_parts[2].text, "ws-after");

    // History reconstructs that textEdit through the hidden WorkspaceEdit path
    // so the extra target files and file operations survive.
    let (history_parts, history_metadata) =
        send_and_collect_chat(&mut h, timeout, 3, "history");
    assert_eq!(
        history_metadata,
        json!({ "mode": "history", "historyLength": 4 })
    );
    assert_eq!(history_parts.len(), 1, "parts: {history_parts:?}");
    assert_eq!(history_parts[0].kind, "markdown");
    let report_text = history_parts[0]
        .text
        .strip_prefix("HISTORY:")
        .unwrap_or_else(|| panic!("missing HISTORY report: {}", history_parts[0].text));
    let report: Value = serde_json::from_str(report_text).expect("history report JSON");
    let created_path = workspace.join("src/created.ts").display().to_string();
    let removed_path = workspace.join("src/removed.ts").display().to_string();
    let main_path = workspace.join("src/main.ts").display().to_string();
    let renamed_path = workspace.join("src/renamed.ts").display().to_string();
    assert_eq!(
        report,
        json!({
            "historyLength": 4,
            "requestClass": "ChatRequestTurn",
            "responseClass": "ChatResponseTurn",
            "requestPrompt": "workspace-text-edit",
            "parts": [
                { "kind": "markdown", "value": "ws-before" },
                {
                    "kind": "textEdit",
                    "uri": main_uri,
                    "isDone": false,
                    "hasWorkspaceEdit": true,
                    "edits": [{
                        "startLine": 3,
                        "startCharacter": 2,
                        "endLine": 3,
                        "endCharacter": 7,
                        "newText": "main-edit"
                    }],
                    "workspace": {
                        "entries": [
                            {
                                "uri": main_uri,
                                "startLine": 3,
                                "startCharacter": 2,
                                "endLine": 3,
                                "endCharacter": 7,
                                "text": "main-edit"
                            },
                            {
                                "uri": other_uri,
                                "startLine": 7,
                                "startCharacter": 0,
                                "endLine": 7,
                                "endCharacter": 4,
                                "text": "other-edit"
                            }
                        ],
                        "fileOps": [
                            {
                                "kind": "create",
                                "path": created_path,
                                "oldPath": null,
                                "newPath": null,
                                "overwrite": true,
                                "ignoreIfExists": false,
                                "recursive": false,
                                "ignoreIfNotExists": false
                            },
                            {
                                "kind": "delete",
                                "path": removed_path,
                                "oldPath": null,
                                "newPath": null,
                                "overwrite": false,
                                "ignoreIfExists": false,
                                "recursive": false,
                                "ignoreIfNotExists": true
                            },
                            {
                                "kind": "rename",
                                "path": null,
                                "oldPath": main_path,
                                "newPath": renamed_path,
                                "overwrite": true,
                                "ignoreIfExists": true,
                                "recursive": false,
                                "ignoreIfNotExists": false
                            }
                        ]
                    }
                },
                { "kind": "markdown", "value": "ws-after" }
            ]
        })
    );

    let code = h.shutdown_and_wait(timeout);
    assert_eq!(code, Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn inline_chat_start_commands_forward_options_and_aliases() {
    let root = temp_root("inline-chat-start");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  vscode.commands.registerCommand('acme.inline.startEditor', async function () {
    await vscode.commands.executeCommand('vscode.editorChat.start', {
      message: '/fix this',
      autoSend: true,
      initialRange: {
        start: { line: 2, character: 5 },
        end: { line: 1, character: 2 },
      },
      initialSelection: {
        anchor: { line: 3, character: 4 },
        active: { line: 0, character: 1 },
      },
      position: { line: 2, character: 7 },
      attachments: ['/tmp/a.txt', { fsPath: '/tmp/b.txt' }],
    });
  });
  vscode.commands.registerCommand('acme.inline.startAlias1', async function () {
    await vscode.commands.executeCommand('inlineChat.start', { message: 'next' });
  });
  vscode.commands.registerCommand('acme.inline.startAlias2', async function () {
    await vscode.commands.executeCommand('interactiveEditor.start', { message: 'third' });
  });
  vscode.commands.registerCommand('acme.inline.startMalformed', async function () {
    await vscode.commands.executeCommand('vscode.editorChat.start', {
      message: 'bad',
      autoSend: 'yes',
      attachments: ['/tmp/a.txt'],
    });
  });
  vscode.commands.registerCommand('acme.inline.startMalformedAttachments', async function () {
    await vscode.commands.executeCommand('vscode.editorChat.start', {
      message: 'bad attachments',
      attachments: ['/tmp/a.txt', 42],
    });
  });
  vscode.commands.registerCommand('acme.inline.startBare', async function () {
    await vscode.commands.executeCommand('vscode.editorChat.start');
  });
  return {};
};
"#;
    write_extension(
        &extensions_dir,
        "inline-chat-start",
        &json!({
            "name": "inline-chat-start-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": [],
            "contributes": {
                "commands": [
                    { "command": "acme.inline.startEditor", "title": "Start Editor Inline Chat" },
                    { "command": "acme.inline.startAlias1", "title": "Start Inline Chat Alias" },
                    { "command": "acme.inline.startAlias2", "title": "Start Interactive Editor Alias" },
                    { "command": "acme.inline.startMalformed", "title": "Start Malformed Inline Chat" },
                    { "command": "acme.inline.startMalformedAttachments", "title": "Start Malformed Inline Chat Attachments" },
                    { "command": "acme.inline.startBare", "title": "Start Bare Inline Chat" }
                ]
            }
        }),
        "extension.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let _ = h.wait_ready(timeout);

    let run = |h: &mut HostHarness, command: &str, request_id: i64| {
        assert!(h
            .host
            .execute_command_with_args(command, vec![], request_id));
        let inline = h
            .wait_for(timeout, |e| {
                matches!(e, ExtHostEvent::InlineChatStart { .. })
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing InlineChatStart for {command}; events: {:?}",
                    h.events
                )
            });
        let result = h
            .wait_for(timeout, |e| {
                matches!(
                    e,
                    ExtHostEvent::CommandResult { request_id: id, .. } if *id == request_id
                )
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing CommandResult for {command}; events: {:?}",
                    h.events
                )
            });
        match result {
            ExtHostEvent::CommandResult { ok, error, .. } => {
                assert!(ok, "command {command} failed: {error:?}");
            }
            other => unreachable!("unexpected event: {other:?}"),
        }
        match inline {
            ExtHostEvent::InlineChatStart {
                message,
                auto_send,
                initial_range,
                initial_selection,
                position,
                attachments,
            } => (
                message,
                auto_send,
                initial_range,
                initial_selection,
                position,
                attachments,
            ),
            other => unreachable!("unexpected event: {other:?}"),
        }
    };
    let assert_inline_defaults = |fields: (
        Option<String>,
        bool,
        Option<ExtRange>,
        Option<ExtSelection>,
        Option<ExtPosition>,
        Vec<String>,
    ),
                                 label: &str| {
        let (message, auto_send, range, selection, position, attachments) = fields;
        assert_eq!(message, None, "{label} message");
        assert!(!auto_send, "{label} auto_send");
        assert_eq!(range, None, "{label} initial_range");
        assert_eq!(selection, None, "{label} initial_selection");
        assert_eq!(position, None, "{label} position");
        assert!(attachments.is_empty(), "{label} attachments: {attachments:?}");
    };

    let (message, auto_send, range, selection, position, attachments) =
        run(&mut h, "acme.inline.startEditor", 1);
    assert_eq!(message.as_deref(), Some("/fix this"));
    assert!(auto_send);
    assert_eq!(
        range,
        Some(ExtRange {
            start: ExtPosition::new(1, 2),
            end: ExtPosition::new(2, 5),
        })
    );
    assert_eq!(
        selection,
        Some(ExtSelection::new(
            ExtPosition::new(3, 4),
            ExtPosition::new(0, 1),
        ))
    );
    assert_eq!(position, Some(ExtPosition::new(2, 7)));
    assert_eq!(
        attachments,
        vec!["/tmp/a.txt".to_string(), "/tmp/b.txt".to_string()]
    );

    let (message, auto_send, range, selection, position, attachments) =
        run(&mut h, "acme.inline.startAlias1", 2);
    assert_eq!(message.as_deref(), Some("next"));
    assert!(!auto_send);
    assert_eq!(range, None);
    assert_eq!(selection, None);
    assert_eq!(position, None);
    assert!(attachments.is_empty());

    let (message, auto_send, range, selection, position, attachments) =
        run(&mut h, "acme.inline.startAlias2", 3);
    assert_eq!(message.as_deref(), Some("third"));
    assert!(!auto_send);
    assert_eq!(range, None);
    assert_eq!(selection, None);
    assert_eq!(position, None);
    assert!(attachments.is_empty());

    // Any malformed field rejects the whole options object; the inline chat
    // still opens with all defaults.
    assert_inline_defaults(
        run(&mut h, "acme.inline.startMalformed", 4),
        "malformed autoSend",
    );
    assert_inline_defaults(
        run(&mut h, "acme.inline.startMalformedAttachments", 5),
        "malformed attachments",
    );
    assert_inline_defaults(run(&mut h, "acme.inline.startBare", 6), "bare command");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chat_request_editor_context_location_and_data() {
    let root = temp_root("chat-editor-context");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    let source = r#"
const vscode = require('vscode');

exports.activate = function () {
  vscode.chat.createChatParticipant(
    'acme.inline.assistant',
    async function (request, context, stream, token) {
      const data = request.location2;
      const hasEditorData = data instanceof vscode.ChatRequestEditorData;
      const summary = {
        location: request.location,
        editorLocation: request.location === vscode.ChatLocation.Editor,
        panelLocation: request.location === vscode.ChatLocation.Panel,
        hasEditorData,
        location2Defined: request.location2 !== undefined,
        command: request.command || '',
        prompt: request.prompt,
      };
      if (hasEditorData) {
        const selection = data.selection;
        const whole = data.wholeRange;
        summary.fileName = data.document.fileName;
        summary.uri = data.document.uri.fsPath;
        summary.languageId = data.document.languageId;
        summary.version = data.document.version;
        summary.text = data.document.getText();
        summary.anchor = [selection.anchor.line, selection.anchor.character];
        summary.active = [selection.active.line, selection.active.character];
        summary.whole = [
          [whole.start.line, whole.start.character],
          [whole.end.line, whole.end.character],
        ];
      }
      stream.markdown(JSON.stringify(summary));
      return {};
    }
  );
  return {};
};
"#;
    write_extension(
        &extensions_dir,
        "inline-chat",
        &json!({
            "name": "inline-chat-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "extension.js",
            "activationEvents": [],
            "contributes": {
                "chatParticipants": [{
                    "id": "acme.inline.assistant",
                    "name": "assistant",
                    "fullName": "Inline Assistant",
                    "description": "Inline chat fixture",
                    "locations": ["editor"],
                    "commands": [{
                        "name": "fix",
                        "title": "Fix",
                        "description": "Fix the selection"
                    }]
                }]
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
    let _ = h.wait_ready(timeout);

    let wait_summary = |h: &mut HostHarness, request_id: i64| -> Value {
        let part = h
            .wait_for(timeout, |e| {
                matches!(
                    e,
                    ExtHostEvent::ChatPart { request_id: rid, part }
                        if *rid == request_id && part.kind == "markdown"
                )
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing markdown summary for {request_id}; events: {:?}",
                    h.events
                )
            });
        let text = match part {
            ExtHostEvent::ChatPart { part, .. } => part.text,
            other => unreachable!("unexpected event: {other:?}"),
        };
        let summary: Value = serde_json::from_str(&text)
            .unwrap_or_else(|err| panic!("invalid JSON summary for {request_id}: {err}: {text}"));
        let done = h
            .wait_for(timeout, |e| {
                matches!(e, ExtHostEvent::ChatDone { request_id: rid, .. } if *rid == request_id)
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing ChatDone for {request_id}; events: {:?}",
                    h.events
                )
            });
        match done {
            ExtHostEvent::ChatDone {
                ok,
                error,
                cancelled,
                ..
            } => {
                assert!(ok, "chat request {request_id} failed: {error:?}");
                assert_eq!(error, None);
                assert!(!cancelled);
            }
            other => unreachable!("unexpected event: {other:?}"),
        }
        summary
    };

    // Editor-located request carries ChatLocation.Editor and a real
    // ChatRequestEditorData with the full document snapshot, selection and
    // whole range.
    let inline_path = workspace.join("inline.rs");
    assert!(h.host.send_chat_request_in_editor(
        101,
        "acme.inline.assistant",
        Some("fix"),
        "change beta",
        ExtChatEditorContext {
            path: inline_path.clone(),
            language_id: "rust".into(),
            text: "alpha\nbeta line\ngamma".into(),
            version: 7,
            selection: Some(ExtSelection::new(
                ExtPosition::new(1, 2),
                ExtPosition::new(1, 6),
            )),
            whole_range: Some(ExtRange {
                start: ExtPosition::new(0, 0),
                end: ExtPosition::new(2, 5),
            }),
        },
    ));
    let summary = wait_summary(&mut h, 101);
    let inline_path_text = inline_path.to_string_lossy().to_string();
    assert_eq!(summary["location"], json!(4));
    assert_eq!(summary["editorLocation"], json!(true));
    assert_eq!(summary["panelLocation"], json!(false));
    assert_eq!(summary["hasEditorData"], json!(true));
    assert_eq!(summary["location2Defined"], json!(true));
    assert_eq!(
        summary["fileName"].as_str(),
        Some(inline_path_text.as_str())
    );
    assert_eq!(summary["uri"].as_str(), Some(inline_path_text.as_str()));
    assert_eq!(summary["languageId"], json!("rust"));
    assert_eq!(summary["version"], json!(7));
    assert_eq!(summary["text"], json!("alpha\nbeta line\ngamma"));
    assert_eq!(summary["anchor"], json!([1, 2]));
    assert_eq!(summary["active"], json!([1, 6]));
    assert_eq!(summary["whole"], json!([[0, 0], [2, 5]]));
    assert_eq!(summary["command"], json!("fix"));
    assert_eq!(summary["prompt"], json!("change beta"));

    // Panel requests keep the panel location and have no editor data.
    assert!(h.host.send_chat_request(
        102,
        "acme.inline.assistant",
        None,
        "panel prompt",
    ));
    let summary = wait_summary(&mut h, 102);
    assert_eq!(summary["location"], json!(1));
    assert_eq!(summary["panelLocation"], json!(true));
    assert_eq!(summary["editorLocation"], json!(false));
    assert_eq!(summary["hasEditorData"], json!(false));
    assert_eq!(summary["location2Defined"], json!(false));
    assert_eq!(summary["command"], json!(""));
    assert_eq!(summary["prompt"], json!("panel prompt"));
    assert!(summary.get("fileName").is_none());

    // Absent optional fields fall back to (0,0)-(0,0) selection and the full
    // document range.
    let defaults_path = workspace.join("inline_defaults.rs");
    assert!(h.host.send_chat_request_in_editor(
        103,
        "acme.inline.assistant",
        None,
        "defaults",
        ExtChatEditorContext {
            path: defaults_path.clone(),
            language_id: "rust".into(),
            text: "one\ntwo".into(),
            version: 1,
            selection: None,
            whole_range: None,
        },
    ));
    let summary = wait_summary(&mut h, 103);
    let defaults_path_text = defaults_path.to_string_lossy().to_string();
    assert_eq!(summary["location"], json!(4));
    assert_eq!(summary["editorLocation"], json!(true));
    assert_eq!(summary["hasEditorData"], json!(true));
    assert_eq!(
        summary["fileName"].as_str(),
        Some(defaults_path_text.as_str())
    );
    assert_eq!(summary["languageId"], json!("rust"));
    assert_eq!(summary["version"], json!(1));
    assert_eq!(summary["text"], json!("one\ntwo"));
    assert_eq!(summary["anchor"], json!([0, 0]));
    assert_eq!(summary["active"], json!([0, 0]));
    assert_eq!(summary["whole"], json!([[0, 0], [1, 3]]));
    assert_eq!(summary["command"], json!(""));
    assert_eq!(summary["prompt"], json!("defaults"));

    // Missing/invalid editor context leaves location2 undefined but still
    // completes the editor request without crashing or hanging.
    assert!(h.host.send_chat_request_in_editor(
        104,
        "acme.inline.assistant",
        Some("fix"),
        "invalid context",
        ExtChatEditorContext {
            path: PathBuf::new(),
            language_id: "rust".into(),
            text: "ignored".into(),
            version: 3,
            selection: Some(ExtSelection::new(
                ExtPosition::new(0, 0),
                ExtPosition::new(0, 1),
            )),
            whole_range: None,
        },
    ));
    let summary = wait_summary(&mut h, 104);
    assert_eq!(summary["location"], json!(4));
    assert_eq!(summary["editorLocation"], json!(true));
    assert_eq!(summary["panelLocation"], json!(false));
    assert_eq!(summary["hasEditorData"], json!(false));
    assert_eq!(summary["location2Defined"], json!(false));
    assert_eq!(summary["command"], json!("fix"));
    assert_eq!(summary["prompt"], json!("invalid context"));
    assert!(summary.get("fileName").is_none());

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn extensionless_and_directory_mains_and_no_main_extensions_activate() {
    let root = temp_root("main-resolution");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    // Node resolution accepts `main` without the `.js` suffix; real extensions
    // such as ms-python.python use `./out/client/extension`.
    write_extension(
        &extensions_dir,
        "extensionless",
        &json!({
            "name": "extensionless-ext",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "./out/entry",
            "activationEvents": ["onCommand:entry.run"],
            "contributes": {
                "commands": [{ "command": "entry.run", "title": "Entry" }]
            }
        }),
        "out/entry.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('entry.run', function () { return 'entry-ok'; });
  return {};
};
"#,
    );

    // `main` may also point at a directory containing index.js.
    write_extension(
        &extensions_dir,
        "directory-main",
        &json!({
            "name": "directory-ext",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "./lib",
            "activationEvents": ["onCommand:dir.run"],
            "contributes": {
                "commands": [{ "command": "dir.run", "title": "Directory" }]
            }
        }),
        "lib/index.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('dir.run', function () { return 'dir-ok'; });
  return {};
};
"#,
    );

    // A declarative extension with no `main` is valid: no module is loaded,
    // activation is a no-op and must not fail looking for index.js.
    let declarative_dir = extensions_dir.join("declarative");
    fs::create_dir_all(&declarative_dir).unwrap();
    fs::write(
        declarative_dir.join("package.json"),
        serde_json::to_string_pretty(&json!({
            "name": "declarative-ext",
            "publisher": "acme",
            "version": "1.0.0",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [{ "command": "declarative.run", "title": "Declarative" }]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, commands) = h.wait_ready(timeout);
    assert_eq!(extensions.len(), 3, "extensions: {extensions:?}");
    assert!(command_exists(&commands, "entry.run").is_some());
    assert!(command_exists(&commands, "dir.run").is_some());
    assert!(command_exists(&commands, "declarative.run").is_some());

    let declarative_log = h
        .wait_for(timeout, |e| match e {
            ExtHostEvent::Log { message } => message == "[acme.declarative-ext] activated",
            _ => false,
        })
        .unwrap_or_else(|| panic!("manifest-only extension should activate; events: {:?}", h.events));
    match declarative_log {
        ExtHostEvent::Log { message } => assert_eq!(message, "[acme.declarative-ext] activated"),
        other => unreachable!("unexpected: {other:?}"),
    }

    for (req_id, command) in [(1, "entry.run"), (2, "dir.run"), (3, "declarative.run")] {
        assert!(h.host.execute_command(command, req_id));
    }
    let mut results = std::collections::HashMap::new();
    let deadline = Instant::now() + timeout;
    while results.len() < 3 && Instant::now() < deadline {
        if let Some(event) = h.wait_for(
            deadline.saturating_duration_since(Instant::now()),
            |e| matches!(e, ExtHostEvent::CommandResult { .. }),
        ) {
            match event {
                ExtHostEvent::CommandResult {
                    request_id,
                    ok,
                    error,
                    result,
                } => {
                    results.insert(request_id, (ok, error, result));
                }
                other => unreachable!("unexpected: {other:?}"),
            }
        }
    }
    for (req_id, command, expected) in [
        (1, "entry.run", Some("entry-ok")),
        (2, "dir.run", Some("dir-ok")),
        (3, "declarative.run", None),
    ] {
        let (ok, error, result) = results
            .remove(&req_id)
            .unwrap_or_else(|| panic!("missing result for {command}"));
        if let Some(expected) = expected {
            assert!(ok, "{command} failed: {error:?}");
            assert_eq!(result, Some(json!(expected)), "{command}");
        } else {
            // No JS module is loaded, so the contributed command is unavailable.
            assert!(!ok, "{command} unexpectedly succeeded: {result:?}");
            assert!(error.unwrap_or_default().contains(command));
        }
    }

    let failures: Vec<_> = h
        .events
        .iter()
        .chain(h.rx.try_iter().collect::<Vec<_>>().iter())
        .filter_map(|event| match event {
            ExtHostEvent::Log { message } if message.contains("activation failed") => {
                Some(message.clone())
            }
            _ => None,
        })
        .collect();
    assert!(failures.is_empty(), "unexpected activation failures: {failures:?}");

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cross_extension_exports_are_live_after_activate() {
    let root = temp_root("cross-exports");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();

    write_extension(
        &extensions_dir,
        "provider",
        &json!({
            "name": "provider",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:provider.ping"],
            "contributes": {
                "commands": [{ "command": "provider.ping", "title": "Provider Ping" }]
            }
        }),
        "extension.js",
        r#"
exports.activate = function () {
  return { value: 'live-api' };
};
"#,
    );

    write_extension(
        &extensions_dir,
        "consumer",
        &json!({
            "name": "consumer",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:consumer.run"],
            "contributes": {
                "commands": [{ "command": "consumer.run", "title": "Consumer Run" }]
            }
        }),
        "extension.js",
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('consumer.run', async function () {
    const ext = vscode.extensions.getExtension('acme.provider');
    if (!ext) return 'missing';
    const beforeType = typeof ext.exports;
    const beforeActive = ext.isActive;
    const api = await ext.activate();
    const afterActive = ext.isActive;
    const live = ext.exports;
    return [
      beforeType,
      beforeActive,
      afterActive,
      api && api.value,
      live && live.value
    ].join('|');
  });
};
"#,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    assert!(h.host.execute_command("consumer.run", 11));
    let result = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::CommandResult { request_id: 11, .. }))
        .expect("consumer.run result");
    match result {
        ExtHostEvent::CommandResult { ok, error, result, .. } => {
            assert!(ok, "consumer.run failed: {error:?}");
            assert_eq!(result, Some(json!("undefined|false|true|live-api|live-api")));
        }
        other => unreachable!("unexpected: {other:?}"),
    }

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn shim_stable_api_parity_round_trip() {
    let root = temp_root("stable-api-parity");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("hello.txt"), "abc").unwrap();
    fs::write(
        workspace.join("demo.ipynb"),
        r##"{
  "cells": [
    {"cell_type": "markdown", "source": ["# Heading\n"], "metadata": {}},
    {
      "cell_type": "code",
      "source": ["print(42)\n"],
      "metadata": {},
      "execution_count": 1,
      "outputs": [
        {"output_type": "stream", "name": "stdout", "text": ["42\n"]},
        {"output_type": "error", "ename": "ValueError", "evalue": "bad", "traceback": ["line1", "line2"]}
      ]
    }
  ],
  "metadata": {
    "kernelspec": {"language": "python", "name": "python3"},
    "language_info": {"name": "python"}
  },
  "nbformat": 4,
  "nbformat_minor": 5
}
"##,
    )
    .unwrap();

    let source = r#"
const vscode = require('vscode');
const waitEvents = [];
const openedNotebooks = [];

exports.activate = function () {
  vscode.workspace.onWillSaveTextDocument(function (event) {
    waitEvents.push(event.reason + ':' + event.document.fileName.split('/').pop());
    if (event.document.fileName.endsWith('hello.txt') && event.reason === vscode.TextDocumentSaveReason.Manual) {
      event.waitUntil(Promise.resolve([
        vscode.TextEdit.insert(new vscode.Position(0, 0), 'PRE:')
      ]));
    }
  });
  vscode.workspace.onDidOpenNotebookDocument(function (doc) {
    openedNotebooks.push(doc.uri.scheme + ':' + doc.cellCount);
  });

  vscode.commands.registerCommand('sample.api', async function () {
    const root = vscode.workspace.rootPath;
    const uri = vscode.Uri.file(root + '/hello.txt');
    const doc = vscode.window.activeTextEditor.document;

    const snippetReplace = vscode.SnippetTextEdit.replace(
      new vscode.Range(0, 0, 0, 1),
      new vscode.SnippetString('x')
    );
    const snippetInsert = vscode.SnippetTextEdit.insert(
      new vscode.Position(1, 2),
      new vscode.SnippetString('y')
    );
    const classes = [
      snippetReplace.range.end.character,
      snippetInsert.range.start.line + ',' + snippetInsert.range.end.character,
      snippetReplace.snippet.value,
      new vscode.InlineValueText(new vscode.Range(0, 0, 0, 1), 'v = 1').text,
      new vscode.InlineValueVariableLookup(new vscode.Range(0, 0, 0, 1), 'foo').caseSensitiveLookup,
      String(new vscode.InlineValueEvaluatableExpression(new vscode.Range(0, 0, 0, 1)).expression),
      new vscode.SemanticTokensEdits([new vscode.SemanticTokensEdit(0, 1)], 'r1').resultId,
      vscode.ColorThemeKind.HighContrastLight
    ].join('|');

    const tokenInfo = await vscode.languages.getTokenInformationAtPosition(
      doc,
      new vscode.Position(0, 1)
    );
    const tokenOk =
      tokenInfo.type === vscode.StandardTokenType.Other && tokenInfo.range.start.line === 0;

    const dt = new vscode.DataTransfer();
    dt.set('Text/Plain', 'hello');
    dt.set('application/json', { a: 1 });
    const dtKeys = [];
    dt.forEach(function (_item, mime) { dtKeys.push(mime); });
    const dtIterated = Array.from(dt[Symbol.iterator]()).map(function (pair) { return pair[0]; });
    const dtPlain = await dt.get('text/plain').asString();
    const dtJson = await dt.get('APPLICATION/JSON').asString();
    const dtSame = dt.get('TEXT/PLAIN') === dt.get('text/plain');
    const dtItem = new vscode.DataTransferItem({ v: 2 });
    const dtFile = { name: 'a.txt', uri: uri, data: async function () { return new Uint8Array([1]); } };
    const dtFileItem = new vscode.DataTransferItem(dtFile);
    const dataSummary = [
      dtKeys.sort().join(','),
      dtIterated.sort().join(','),
      dtPlain,
      dtJson,
      dtSame,
      dtItem.value.v,
      dtFileItem.asFile() === dtFile,
      dt.get('text/plain').asFile() === undefined
    ].join('|');

    const oText = vscode.NotebookCellOutputItem.text('hello');
    const oJson = vscode.NotebookCellOutputItem.json({ ok: true }, 'application/vnd.test+json');
    const oOut = vscode.NotebookCellOutputItem.stdout('out\n');
    const oErr = vscode.NotebookCellOutputItem.stderr('err\n');
    const oError = vscode.NotebookCellOutputItem.error({ name: 'E', message: 'boom' });
    const output = new vscode.NotebookCellOutput([oOut, oErr, oText, oJson, oError], { tag: 1 });
    const decodedText = await vscode.workspace.decode(oText.data);
    const decodedJson = JSON.parse(await vscode.workspace.decode(oJson.data));
    const decodedError = JSON.parse(await vscode.workspace.decode(oError.data));
    const statusItem = new vscode.NotebookCellStatusBarItem(
      'st',
      vscode.NotebookCellStatusBarAlignment.Right
    );
    const statusProvider = vscode.notebooks.registerNotebookCellStatusBarItemProvider(
      'jupyter-notebook',
      { provideCellStatusBarItems: function () { return statusItem; } }
    );
    const statusOk =
      statusItem.alignment === 2 && statusItem.text === 'st' &&
      typeof statusProvider.dispose === 'function';
    statusProvider.dispose();
    const outputsSummary = [
      oText.mime,
      oJson.mime,
      oOut.mime,
      oErr.mime,
      oError.mime,
      decodedText,
      decodedJson.ok,
      decodedError.name + ':' + decodedError.message,
      output.items.length,
      output.metadata.tag,
      statusOk
    ].join('|');

    const data = new vscode.NotebookData([
      new vscode.NotebookCellData(vscode.NotebookCellKind.Markup, '# Title\n', 'markdown'),
      new vscode.NotebookCellData(vscode.NotebookCellKind.Code, 'print(1)\n', 'python')
    ]);
    data.cells[1].outputs = [output];
    data.metadata = { custom: { x: 1 } };
    const untitled = await vscode.workspace.openNotebookDocument('jupyter-notebook', data);
    const untitledSummary = [
      untitled.uri.scheme,
      untitled.isUntitled,
      untitled.notebookType,
      untitled.cellCount,
      untitled.cellAt(0).kind,
      untitled.cellAt(0).document.languageId,
      JSON.stringify(untitled.cellAt(1).document.getText()),
      untitled.cellAt(1).outputs.length,
      untitled.cellAt(1).outputs[0].items.length,
      untitled.metadata.custom.x
    ].join('|');

    const fileNb = await vscode.workspace.openNotebookDocument(
      vscode.Uri.file(root + '/demo.ipynb')
    );
    const fc0 = fileNb.cellAt(0);
    const fc1 = fileNb.cellAt(1);
    const fileOut0 = await vscode.workspace.decode(fc1.outputs[0].items[0].data);
    const fileErrJson = JSON.parse(await vscode.workspace.decode(fc1.outputs[1].items[0].data));
    const fileInfo = [
      fileNb.notebookType,
      fileNb.cellCount,
      fc0.kind,
      fc0.document.languageId,
      JSON.stringify(fc0.document.getText()),
      fc1.document.languageId,
      JSON.stringify(fc1.document.getText()),
      JSON.stringify(fileOut0),
      fc1.outputs[1].items[0].mime,
      fileErrJson.name + ':' + fileErrJson.message
    ].join('|');

    const decodeOk =
      (await vscode.workspace.decode(new TextEncoder().encode('héllo'))) === 'héllo';
    const encoded = await vscode.workspace.encode('abc');
    const encodedOk = encoded instanceof Uint8Array && encoded.length === 3;
    const trust =
      String(await vscode.workspace.isResourceTrusted(uri)) + ':' +
      String(await vscode.workspace.requestResourceTrust({ uri: uri }));
    const formatter = vscode.workspace.registerResourceLabelFormatter({
      scheme: 'file',
      formatting: { label: '${authority}${path}' }
    });
    const resolver = vscode.workspace.registerRemoteAuthorityResolver('mock', {
      resolve: async function () { return new vscode.ResolvedAuthority('localhost', 1); }
    });
    const tunnel = await vscode.workspace.openTunnel({
      localAddressPort: 9999,
      remoteAddress: { host: 'localhost', port: 9999 }
    });
    const resourceApi = [
      typeof formatter.dispose === 'function',
      typeof resolver.dispose === 'function',
      tunnel === undefined,
      String(vscode.workspace.updateWorkspaceFolders(0, 0))
    ].join('|');
    formatter.dispose();
    resolver.dispose();

    const errorObj = new vscode.RemoteAuthorityResolverError(
      'm',
      vscode.RemoteAuthorityResolverErrorCode.NotAvailable
    );
    const proposed = [
      new vscode.PortAttributes(3000).port,
      vscode.PortAutoForwardAction.Ignore,
      vscode.CommentState.Draft,
      vscode.CommentThreadApplicability.Outdated,
      vscode.CommentThreadFocus.Reply,
      vscode.ExternalUriOpenerPriority.Preferred,
      vscode.StructuralDiffClassification.Implementation,
      vscode.TestResultState.Failed,
      vscode.CandidatePortSource.Output,
      vscode.RemoteAuthorityResolverError.isNotAvailable(errorObj),
      new vscode.ResolvedAuthority('h', 1, 'tok').port,
      new vscode.ManagedResolvedAuthority(async function () {}) instanceof
        vscode.ManagedResolvedAuthority,
      new vscode.DebugVisualization(uri).uri.scheme,
      new vscode.NotebookRendererScript(uri, 'auto').requiresMessaging,
      new vscode.TabInputInteractiveWindow(uri).uri.scheme,
      new vscode.TabInputTextMerge(uri, uri, uri).input2 === uri,
      new vscode.TabInputTextMultiDiff([{ uri: uri }]).textDiffs.length
    ].join('|');

    const debugOk = [
      typeof vscode.DebugThread === 'function',
      typeof vscode.DebugStackFrame === 'function',
      typeof vscode.debug.onDidChangeActiveStackItem === 'function',
      vscode.debug.activeStackItem === undefined
    ].join('|');
    const miscApi = [
      typeof vscode.window.errorMessage === 'function',
      typeof vscode.window.registerShareProvider === 'function',
      typeof vscode.window.registerQuickDiffProvider === 'function',
      typeof vscode.workspace.registerQuickDiffProvider === 'function',
      Array.isArray(vscode.extensions.allAcrossExtensionHosts) &&
        vscode.extensions.allAcrossExtensionHosts.length === 1,
      typeof vscode.workspace.onWillSaveTextDocument === 'function',
      typeof vscode.workspace.save === 'function',
      typeof vscode.workspace.saveAll === 'function',
      String(vscode.workspace.isAgentManaged),
      typeof vscode.workspace.onDidChangeWorkspaceTrustedFolders === 'function'
    ].join('|');

    const saved = await doc.save();
    return JSON.stringify({
      classes: classes,
      tokens: tokenOk,
      data: dataSummary,
      outputs: outputsSummary,
      untitled: untitledSummary,
      file: fileInfo,
      notebookCount: vscode.workspace.notebookDocuments.length,
      openedNotebooks: openedNotebooks.join(','),
      decode: decodeOk && encodedOk,
      trust: trust,
      resources: resourceApi,
      proposed: proposed,
      debug: debugOk,
      misc: miscApi,
      saved: saved,
      willSave: waitEvents.join(',')
    });
  });
  return {};
};
"#;
    write_extension(
        &extensions_dir,
        "api-ext",
        &json!({
            "name": "api-ext",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["onCommand:sample.api"],
            "contributes": { "commands": [{ "command": "sample.api", "title": "API" }] }
        }),
        "index.js",
        source,
    );

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(15);
    h.wait_ready(timeout);
    let hello_path = workspace.join("hello.txt");
    assert!(h.host.did_open(
        hello_path.clone(),
        "plaintext".to_string(),
        "abc".to_string(),
        1
    ));
    assert!(h.host.set_active_editor(Some(
        ActiveEditorSnapshot::new(&hello_path, "plaintext", "abc").with_version(1)
    )));
    assert!(h.host.execute_command("sample.api", 21));

    // onWillSaveTextDocument waitUntil edits must be applied before save.
    let edit = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::ApplyWorkspaceEdit { .. }))
        .expect("will-save applyEdit request");
    match edit {
        ExtHostEvent::ApplyWorkspaceEdit {
            request_id,
            edits,
            file_operations,
        } => {
            assert_eq!(
                edits,
                vec![ExtWorkspaceTextEdit {
                    path: hello_path.clone(),
                    start: ExtPosition::new(0, 0),
                    end: ExtPosition::new(0, 0),
                    text: "PRE:".to_string(),
                }]
            );
            assert!(file_operations.is_empty());
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let save = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::SaveDocument { .. }))
        .expect("document.save request after will-save edits");
    match save {
        ExtHostEvent::SaveDocument { request_id, path } => {
            assert_eq!(path, hello_path);
            assert!(h.host.ack_request(request_id, true, None));
        }
        other => unreachable!("unexpected: {other:?}"),
    }
    let result = h
        .wait_for(timeout, |e| matches!(e, ExtHostEvent::CommandResult { request_id: 21, .. }))
        .expect("sample.api result");
    let summary: Value = match result {
        ExtHostEvent::CommandResult {
            ok,
            error,
            result,
            ..
        } => {
            assert!(ok, "sample.api failed: {error:?}");
            let value = result.expect("sample.api should return JSON");
            let text = value.as_str().unwrap_or_else(|| panic!("expected string: {value}"));
            serde_json::from_str(text).expect("summary should be JSON")
        }
        other => unreachable!("unexpected: {other:?}"),
    };

    assert_eq!(summary["classes"], json!("1|1,2|x|v = 1|true|undefined|r1|4"));
    assert_eq!(summary["tokens"], json!(true));
    assert_eq!(
        summary["data"],
        json!("application/json,text/plain|application/json,text/plain|hello|{\"a\":1}|true|2|true|true")
    );
    assert_eq!(
        summary["outputs"],
        json!("text/plain|application/vnd.test+json|application/vnd.code.notebook.stdout|application/vnd.code.notebook.stderr|application/vnd.code.notebook.error|hello|true|E:boom|5|1|true")
    );
    assert_eq!(
        summary["untitled"],
        json!(r#"untitled|true|jupyter-notebook|2|1|markdown|"print(1)\n"|1|5|1"#)
    );
    assert_eq!(
        summary["file"],
        json!(r##"jupyter-notebook|2|1|markdown|"# Heading\n"|python|"print(42)\n"|"42\n"|application/vnd.code.notebook.error|ValueError:bad"##)
    );
    assert_eq!(summary["notebookCount"], json!(2));
    assert_eq!(summary["openedNotebooks"], json!("untitled:2,file:2"));
    assert_eq!(summary["decode"], json!(true));
    assert_eq!(summary["trust"], json!("true:true"));
    assert_eq!(summary["resources"], json!("true|true|true|false"));
    assert_eq!(
        summary["proposed"],
        json!("3000|4|0|1|2|2|2|4|2|true|1|true|file|auto|file|true|1")
    );
    assert_eq!(summary["debug"], json!("true|true|true|true"));
    assert_eq!(
        summary["misc"],
        json!("true|true|true|true|true|true|true|true|false|true")
    );
    assert_eq!(summary["saved"], json!(true));
    assert_eq!(summary["willSave"], json!("1:hello.txt"));

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn command_contribution_metadata() {
    let root = temp_root("command-metadata");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let ext_dir = write_extension(
        &extensions_dir,
        "meta",
        &json!({
            "name": "meta-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "contributes": {
                "commands": [
                    {
                        "command": "meta.localized",
                        "title": "%title%",
                        "shortTitle": "%shortTitle%",
                        "category": "%category%",
                        "enablement": "editorFocus && !isWeb",
                        "when": "config.meta.enabled != false",
                        "description": "%description%",
                        "callbackName": "metaCallback"
                    },
                    { "command": "meta.plain", "title": "Plain" }
                ],
                "views": {
                    "meta": [
                        {
                            "id": "meta.view",
                            "name": "%viewName%",
                            "contextualTitle": "%viewContext%",
                            "accessibilityHelpContent": "%viewHelp%"
                        }
                    ]
                }
            }
        }),
        "extension.js",
        "exports.activate = function () { return {}; };\n",
    );
    fs::write(
        ext_dir.join("package.nls.json"),
        serde_json::to_string_pretty(&json!({
            "title": "Localized Title",
            "shortTitle": "Localized Short",
            "category": "Localized Category",
            "description": "Localized Description",
            "viewName": "Localized View",
            "viewContext": "Localized Context",
            "viewHelp": "Localized Help"
        }))
        .unwrap(),
    )
    .unwrap();

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    let (extensions, commands) = h.wait_ready(timeout);
    assert_eq!(extensions.len(), 1, "extensions: {extensions:?}");

    let localized = command_exists(&commands, "meta.localized")
        .unwrap_or_else(|| panic!("meta.localized missing from {commands:?}"));
    assert_eq!(localized.title, "Localized Title");
    assert_eq!(localized.short_title.as_deref(), Some("Localized Short"));
    assert_eq!(localized.category.as_deref(), Some("Localized Category"));
    assert_eq!(
        localized.description.as_deref(),
        Some("Localized Description")
    );
    assert_eq!(
        localized.enablement.as_deref(),
        Some("editorFocus && !isWeb")
    );
    assert_eq!(
        localized.when.as_deref(),
        Some("config.meta.enabled != false")
    );
    assert_eq!(localized.callback_name.as_deref(), Some("metaCallback"));
    assert_eq!(localized.extension.as_deref(), Some("acme.meta-ext"));

    let plain = command_exists(&commands, "meta.plain")
        .unwrap_or_else(|| panic!("meta.plain missing from {commands:?}"));
    assert_eq!(plain.title, "Plain");
    assert_eq!(plain.enablement, None);
    assert_eq!(plain.short_title, None);
    assert_eq!(plain.when, None);
    assert_eq!(plain.description, None);
    assert_eq!(plain.callback_name, None);

    let view = extensions[0]
        .views
        .iter()
        .find(|view| view.id == "meta.view")
        .expect("meta.view contribution");
    assert_eq!(view.name, "Localized View");
    assert_eq!(view.contextual_title.as_deref(), Some("Localized Context"));
    assert_eq!(
        view.accessibility_help_content.as_deref(),
        Some("Localized Help")
    );

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
}

#[test]
fn deactivate_receives_extension_context_and_disposes_subscriptions() {
    let root = temp_root("deactivate-context");
    let extensions_dir = root.join("extensions");
    let workspace = root.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let marker = root.join("deactivated.txt");
    let source = r#"
const vscode = require('vscode');
const fs = require('fs');
let saved;
let disposed = false;
exports.activate = function (context) {
  saved = context;
  context.subscriptions.push({ dispose() { disposed = true; } });
  vscode.commands.registerCommand('lifecycle.ping', () => 'pong');
};
exports.deactivate = async function (context) {
  if (!context || context !== saved || !Array.isArray(context.subscriptions)) {
    throw new Error('deactivate did not receive the activation context');
  }
  for (const item of context.subscriptions) {
    if (item && typeof item.dispose === 'function') item.dispose();
  }
  context.subscriptions.length = 0;
  fs.writeFileSync(process.env.DEACTIVATE_MARKER, disposed ? 'disposed' : 'missing-dispose');
};
"#;
    write_extension(
        &extensions_dir,
        "lifecycle",
        &json!({
            "name": "lifecycle",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:lifecycle.ping"],
            "contributes": {
                "commands": [{ "command": "lifecycle.ping", "title": "Ping" }]
            }
        }),
        "extension.js",
        source,
    );
    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        env: vec![(
            "DEACTIVATE_MARKER".to_string(),
            marker.to_string_lossy().into_owned(),
        )],
        ..Default::default()
    });
    let timeout = Duration::from_secs(10);
    h.wait_ready(timeout);
    let (ok, error, result) = execute_command_result(&mut h, "lifecycle.ping", 92, timeout);
    assert!(ok, "error: {error:?}");
    assert_eq!(result, Some(json!("pong")));

    assert_eq!(h.shutdown_and_wait(timeout), Some(0));
    let text = fs::read_to_string(&marker).expect("deactivate should run with context");
    assert_eq!(text, "disposed");
    for event in &h.events {
        if let ExtHostEvent::Log { message } = event {
            assert!(
                !message.contains("deactivate failed"),
                "unexpected deactivate error: {message}"
            );
        }
    }
    let _ = fs::remove_dir_all(&root);
}
