// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// Regression coverage for `vscode` shim APIs that real installed extensions
// rely on during activation: configuration direct properties, enums,
// authentication, tabs, drop/paste edits, diff commands, external URI openers,
// proposed chat providers, and Bun's Error stack compatibility.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use bucode::services::exthost::{ExtHostEvent, ExtensionHost, ExtensionHostOptions};
use serde_json::{Value, json};

struct HostHarness {
    host: ExtensionHost,
    rx: Receiver<ExtHostEvent>,
    events: Vec<ExtHostEvent>,
}

impl HostHarness {
    fn start(options: ExtensionHostOptions) -> HostHarness {
        let (tx, rx) = mpsc::channel::<ExtHostEvent>();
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
                return Some(self.events.remove(pos));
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
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_root(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "bucode-exthost-shim-compat-{}-{}",
        name,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn write_compat_extension(extensions_dir: &std::path::Path) {
    let dir = extensions_dir.join("compat-shim");
    fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "name": "compat-shim-ext",
        "publisher": "acme",
        "version": "1.0.0",
        "main": "index.js",
        "activationEvents": ["onStartupFinished"],
        "contributes": {
            "commands": [{ "command": "compat.diffInfo", "title": "Diff Info" }],
            "configuration": {
                "title": "Compat",
                "properties": {
                    "compat.mode": { "type": "string", "default": "balanced" },
                    "compat.nested": {
                        "type": "object",
                        "default": { "enabled": true }
                    }
                }
            }
        }
    });
    fs::write(
        dir.join("package.json"),
        format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap()),
    )
    .unwrap();
    let source = r#"
const vscode = require('vscode');

exports.activate = async function () {
  const snapshot = {};
  try {
    const cfg = vscode.workspace.getConfiguration('compat');
    snapshot.configGet = cfg.get('mode');
    snapshot.configDirect = cfg.mode;
    snapshot.configNested = cfg.nested && cfg.nested.enabled === true;
    const directSnapshot = cfg.nested;
    directSnapshot.enabled = false;
    snapshot.configCloned = cfg.nested && cfg.nested.enabled === true;

    snapshot.enums =
      vscode.TextEditorSelectionChangeKind.Mouse === 2 &&
      vscode.QuickInputButtonLocation.Input === 3 &&
      vscode.NotebookCellKind.Code === 2 &&
      vscode.ChatEditingSessionActionOutcome.Accepted === 1 &&
      vscode.CommentThreadState.Unresolved === 0 &&
      vscode.TreeItemCheckboxState.Checked === 1;

    const emitter = new vscode.EventEmitter();
    const session = {
      id: 'compat-session',
      accessToken: 'token',
      account: { id: 'acct', label: 'Compat Account' },
      scopes: ['read'],
    };
    const provider = {
      onDidChangeSessions: emitter.event,
      async getSessions() { return [session]; },
      async createSession() { return session; },
      async removeSession() {},
    };
    const reg = vscode.authentication.registerAuthenticationProvider('compat', 'Compat', provider);
    const gotSession = await vscode.authentication.getSession('compat', ['read'], { silent: true });
    const accounts = await vscode.authentication.getAccounts('compat');
    reg.dispose();
    snapshot.auth =
      gotSession && gotSession.id === 'compat-session' &&
      accounts.length === 1 && accounts[0].label === 'Compat Account' &&
      (await vscode.authentication.getSession('compat', ['read'])) === undefined;
    emitter.dispose();

    snapshot.tabs =
      Array.isArray(vscode.window.tabGroups.all) &&
      vscode.window.tabGroups.activeTabGroup.isActive === true &&
      vscode.window.tabGroups.activeTabGroup.tabs.length === 0 &&
      new vscode.TabInputText(vscode.Uri.file('/tmp/a')).uri.fsPath === '/tmp/a' &&
      new vscode.TabInputTextDiff(vscode.Uri.file('/tmp/a'), vscode.Uri.file('/tmp/b')).modified.fsPath === '/tmp/b';

    const Kind = vscode.DocumentDropOrPasteEditKind;
    const kind = Kind.Empty.append('github', 'attachment');
    const dropEdit = new vscode.DocumentDropEdit('text', 'Title', kind);
    const pasteEdit = new vscode.DocumentPasteEdit('text', 'Title', kind);
    const dropReg = vscode.languages.registerDocumentDropEditProvider({ language: 'plaintext' }, {});
    const pasteReg = vscode.languages.registerDocumentPasteEditProvider(
      { scheme: 'file' },
      { async provideDocumentPasteEdits() { return []; } },
      { providedPasteEditKinds: [kind] }
    );
    dropReg.dispose();
    pasteReg.dispose();
    snapshot.dropPaste =
      kind.value === 'github.attachment' &&
      kind.contains(Kind.Empty.append('github', 'attachment', 'extra')) &&
      kind.intersects(Kind.Empty.append('github')) &&
      !kind.intersects(Kind.Text) &&
      dropEdit.kind === kind && pasteEdit.title === 'Title';

    const diffReg = vscode.commands.registerDiffInformationCommand(
      'compat.diffInfo',
      (diffInformation) => diffInformation.length
    );
    const openerReg = vscode.window.registerExternalUriOpener(
      'compat.opener',
      { canOpenExternalUri() { return true; }, openExternalUri() {} },
      { schemes: ['https'], label: 'Compat' }
    );
    const decorationReg = vscode.window.registerFileDecorationProvider({});
    snapshot.disposables =
      typeof diffReg.dispose === 'function' &&
      typeof openerReg.dispose === 'function' &&
      typeof decorationReg.dispose === 'function' &&
      vscode.window.activeNotebookEditor === undefined;
    openerReg.dispose();
    decorationReg.dispose();

    const chatRegs = [
      vscode.chat.registerChatSessionItemProvider('compat-chat', {}),
      vscode.chat.registerChatAttachContextProvider('compat-attach', {}),
      vscode.chat.registerChatTabContextProvider({ scheme: 'file' }, 'compat-tab', {}),
      vscode.chat.registerMappedEditsProvider2({ provideMappedEdits() { return []; } }),
    ];
    snapshot.chat = chatRegs.every((reg) => typeof reg.dispose === 'function');
    chatRegs.forEach((reg) => reg.dispose());

    let testResultsChanged = 0;
    const testResultsReg = vscode.tests.onDidChangeTestResults(() => { testResultsChanged++; });
    const ignoredReg = vscode.lm.registerIgnoredFileProvider({
      provideFileIgnored() { return true; },
    });
    const ignored = await vscode.lm.fileIsIgnored(vscode.Uri.file('/tmp/ignored.txt'));
    ignoredReg.dispose();
    const notIgnored = await vscode.lm.fileIsIgnored(vscode.Uri.file('/tmp/kept.txt'));
    testResultsReg.dispose();
    snapshot.testAndIgnored =
      typeof vscode.tests.onDidChangeTestResults === 'function' &&
      Array.isArray(vscode.tests.testResults) &&
      testResultsChanged === 0 &&
      ignored === true &&
      notIgnored === false;

    snapshot.proposedClasses =
      vscode.ChatResponseReferencePart2 === vscode.ChatResponseReferencePart &&
      vscode.LanguageModelTextPart2 === vscode.LanguageModelTextPart &&
      vscode.LanguageModelDataPart2 === vscode.LanguageModelDataPart &&
      vscode.LanguageModelToolResultPart2 === vscode.LanguageModelToolResultPart &&
      vscode.ChatResponseProgressPart2.prototype instanceof vscode.ChatResponseProgressPart &&
      typeof vscode.ChatResponseTextEditPart === 'function' &&
      typeof vscode.ChatResponseNotebookEditPart === 'function' &&
      typeof vscode.ChatResponseMarkdownPart === 'function' &&
      typeof vscode.ChatToolInvocationPart === 'function';

    const part = new vscode.ChatResponseReferencePart(vscode.Uri.file('/tmp/ref.txt'));
    const progress2 = new vscode.ChatResponseProgressPart2('working');
    const workspaceEdit = new vscode.WorkspaceEdit();
    workspaceEdit.replace(
      vscode.Uri.file('/tmp/edit.txt'),
      new vscode.Range(0, 0, 0, 1),
      'x'
    );
    const textEditPart = new vscode.ChatResponseTextEditPart(vscode.Uri.file('/tmp/edit.txt'), workspaceEdit);
    const textEditDonePart = new vscode.ChatResponseTextEditPart(vscode.Uri.file('/tmp/edit.txt'), true);
    const workspaceEditPart = new vscode.ChatResponseWorkspaceEditPart(workspaceEdit);
    const legacyWorkspaceEdits = [{ uri: vscode.Uri.file('/tmp/edit.txt') }];
    const legacyWorkspaceEditPart = new vscode.ChatResponseWorkspaceEditPart(legacyWorkspaceEdits);
    snapshot.proposedParts =
      part.value.fsPath === '/tmp/ref.txt' &&
      progress2.value === 'working' &&
      Array.isArray(textEditPart.edits) &&
      textEditPart.edits.length === 1 &&
      textEditPart.isDone === false &&
      textEditPart._workspaceEdit === workspaceEdit &&
      textEditDonePart.isDone === true &&
      workspaceEditPart.edit === workspaceEdit &&
      Array.isArray(workspaceEditPart.edits) &&
      workspaceEditPart.edits.length === 1 &&
      legacyWorkspaceEditPart.edit === legacyWorkspaceEdits &&
      legacyWorkspaceEditPart.edits === legacyWorkspaceEdits &&
      new vscode.LanguageModelTextPart2('hello').value === 'hello' &&
      new vscode.LanguageModelDataPart2(new TextEncoder().encode('data'), 'text/plain').mimeType === 'text/plain' &&
      new vscode.ChatRequestTurn2('hi', undefined, [], 'agent', undefined, []).prompt === 'hi' &&
      new vscode.ChatResponseTurn2([], {}, 'agent').participant === 'agent';

    const toolPart = new vscode.LanguageModelToolResultPart('call-1', [
      new vscode.LanguageModelTextPart('ok'),
    ]);
    snapshot.proposedEnums =
      vscode.LanguageModelPartAudience.Extension === 2 &&
      vscode.ChatResponseReferencePartStatusKind.Partial === 2 &&
      typeof vscode.ChatResponseWarningPart === 'function' &&
      typeof vscode.ChatResponseConfirmationPart === 'function' &&
      typeof vscode.ChatResponseQuestionCarouselPart === 'function' &&
      toolPart.callId === 'call-1';

    function createErrorType(code, message, Base) {
      function CustomError(n) {
        Error.captureStackTrace(this, this.constructor);
        Object.assign(this, n || {});
        this.code = code;
        this.message = message;
      }
      CustomError.prototype = new (Base || Error)();
      Object.defineProperty(CustomError.prototype, 'constructor', {
        value: CustomError,
        enumerable: false,
      });
      return CustomError;
    }
    const previousPrepare = Error.prepareStackTrace;
    Error.prepareStackTrace = function prepareVslsStack(error, frames) {
      error.vslsStack = frames;
      return previousPrepare(error, frames);
    };
    const RedirectError = createErrorType('ERR_FR_REDIRECTION_FAILURE', 'Redirected');
    const TooManyError = createErrorType('ERR_FR_TOO_MANY_REDIRECTS', 'Too many', RedirectError);
    const redirectError = new TooManyError();
    Error.prepareStackTrace = previousPrepare;
    snapshot.errorStack = redirectError.code === 'ERR_FR_TOO_MANY_REDIRECTS';
  } catch (err) {
    snapshot.threw = String(err && err.stack ? err.stack : err);
  }
  vscode.window.showInformationMessage('compat-shim:' + JSON.stringify(snapshot));
};

exports.deactivate = function () {};
"#;
    fs::write(dir.join("index.js"), source).unwrap();
}

#[test]
fn shim_covers_extensions_activation_apis() {
    let root = temp_root("apis");
    let extensions_dir = root.0.join("extensions");
    let workspace = root.0.join("workspace");
    let cache_dir = root.0.join("cache");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write_compat_extension(&extensions_dir);

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        cache_dir: Some(cache_dir),
        ..Default::default()
    });
    let timeout = Duration::from_secs(15);
    h.wait_for(timeout, |event| matches!(event, ExtHostEvent::Ready { .. }))
        .unwrap_or_else(|| panic!("timed out waiting for Ready; events: {:?}", h.events));

    let message = h
        .wait_for(timeout, |event| {
            matches!(event, ExtHostEvent::Message { text, .. } if text.starts_with("compat-shim:"))
        })
        .unwrap_or_else(|| panic!("missing compat-shim message; events: {:?}", h.events));
    let snapshot: Value = match message {
        ExtHostEvent::Message { text, .. } => {
            serde_json::from_str(text.strip_prefix("compat-shim:").unwrap())
                .expect("compat snapshot JSON")
        }
        other => unreachable!("unexpected event: {other:?}"),
    };
    assert_eq!(snapshot["threw"], Value::Null, "snapshot: {snapshot}");
    assert_eq!(snapshot["configGet"], json!("balanced"));
    assert_eq!(snapshot["configDirect"], json!("balanced"));
    assert_eq!(snapshot["configNested"], json!(true));
    assert_eq!(snapshot["configCloned"], json!(true));
    assert_eq!(snapshot["enums"], json!(true));
    assert_eq!(snapshot["auth"], json!(true));
    assert_eq!(snapshot["tabs"], json!(true));
    assert_eq!(snapshot["dropPaste"], json!(true));
    assert_eq!(snapshot["disposables"], json!(true));
    assert_eq!(snapshot["chat"], json!(true));
    assert_eq!(snapshot["testAndIgnored"], json!(true));
    assert_eq!(snapshot["proposedClasses"], json!(true));
    assert_eq!(snapshot["proposedParts"], json!(true));
    assert_eq!(snapshot["proposedEnums"], json!(true));
    assert_eq!(snapshot["errorStack"], json!(true));

    assert!(
        h.events
            .iter()
            .all(|event| !matches!(event, ExtHostEvent::ExtensionFailed { .. }))
    );
    assert!(h.host.execute_command("compat.diffInfo", 43));
    let result = h
        .wait_for(timeout, |event| {
            matches!(event, ExtHostEvent::CommandResult { request_id: 43, .. })
        })
        .unwrap_or_else(|| panic!("missing compat.diffInfo result; events: {:?}", h.events));
    match result {
        ExtHostEvent::CommandResult {
            ok, error, result, ..
        } => {
            assert!(ok, "error: {error:?}");
            assert_eq!(result, Some(json!(0)));
        }
        other => unreachable!("unexpected event: {other:?}"),
    }

    h.host.shutdown();
    h.wait_for(timeout, |event| {
        matches!(event, ExtHostEvent::Exited { .. })
    })
    .unwrap_or_else(|| panic!("timed out waiting for Exited; events: {:?}", h.events));
}
