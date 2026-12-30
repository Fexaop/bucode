// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// Regression coverage for host-side compatibility metadata exposed to real
// extensions: `product.json`, default `VSCODE_NLS_CONFIG`, and
// `context.extension`.

use std::fs;
use std::path::{Path, PathBuf};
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

    fn wait_ready(&mut self, timeout: Duration) {
        self.wait_for(timeout, |event| matches!(event, ExtHostEvent::Ready { .. }))
            .unwrap_or_else(|| panic!("timed out waiting for Ready; events: {:?}", self.events));
    }

    fn shutdown_and_wait(&mut self, timeout: Duration) {
        self.host.shutdown();
        self.wait_for(timeout, |event| matches!(event, ExtHostEvent::Exited { .. }))
            .unwrap_or_else(|| panic!("timed out waiting for Exited; events: {:?}", self.events));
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
        "bucode-exthost-compat-{}-{}",
        name,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn find_product_json(root: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        if path.is_dir() {
            let direct = path.join("product.json");
            if direct.is_file() {
                return Some(direct);
            }
            if let Some(found) = find_product_json(&path) {
                return Some(found);
            }
        }
    }
    None
}

fn write_compat_extension(extensions_dir: &Path) -> PathBuf {
    let dir = extensions_dir.join("compat");
    fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "name": "compat-ext",
        "publisher": "acme",
        "version": "1.2.3",
        "main": "index.js",
        "extensionKind": ["ui"],
        "activationEvents": ["onStartupFinished"],
        "contributes": {
            "commands": [{ "command": "compat.context", "title": "Compat Context" }]
        }
    });
    fs::write(
        dir.join("package.json"),
        format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap()),
    )
    .unwrap();
    let source = r#"
const vscode = require('vscode');
const fs = require('fs');
const path = require('path');

exports.activate = function (context) {
  const ext = context.extension;
  const shimExt = vscode.extensions.getExtension(ext.id);
  let nls = null;
  let nlsError = null;
  try {
    nls = JSON.parse(process.env.VSCODE_NLS_CONFIG || '');
  } catch (err) {
    nlsError = String(err && err.message ? err.message : err);
  }
  let product = null;
  try {
    product = JSON.parse(
      fs.readFileSync(path.join(vscode.env.appRoot, 'product.json'), 'utf8')
    );
  } catch (err) {
    product = { error: String(err && err.message ? err.message : err) };
  }
  const snapshot = {
    nlsError,
    nlsLocale: nls && nls.locale,
    nlsUserLocale: nls && nls.userLocale,
    nlsOsLocale: nls && nls.osLocale,
    nlsResolvedLanguage: nls && nls.resolvedLanguage,
    nlsDefaultLanguage: nls && nls.defaultLanguage,
    nlsAvailableLanguages: nls && typeof nls.availableLanguages === 'object' && !Array.isArray(nls.availableLanguages),
    id: ext.id,
    extensionPath: ext.extensionPath,
    extensionUriPath: ext.extensionUri && ext.extensionUri.fsPath,
    extensionUriScheme: ext.extensionUri && ext.extensionUri.scheme,
    packageName: ext.packageJSON && ext.packageJSON.name,
    packageVersion: ext.packageJSON && ext.packageJSON.version,
    extensionKind: ext.extensionKind,
    isActiveDuringActivate: ext.isActive,
    exportsDuringActivate: ext.exports === undefined,
    contextPathMatches: context.extensionPath === ext.extensionPath,
    contextExtensionUriMatches:
      context.extensionUri && ext.extensionUri && context.extensionUri.toString() === ext.extensionUri.toString(),
    product,
  };
  vscode.window.showInformationMessage('compat:init:' + JSON.stringify(snapshot));
  vscode.commands.registerCommand('compat.context', async function () {
    const api = await ext.activate();
    return {
      isActiveAfter: ext.isActive,
      shimIsActiveAfter: shimExt && shimExt.isActive,
      exportsValue: ext.exports && ext.exports.value,
      shimExportsValue: shimExt && shimExt.exports && shimExt.exports.value,
      activateReturnsSame: api === ext.exports,
    };
  });
  return { value: 'live-api' };
};
"#;
    fs::write(dir.join("index.js"), source).unwrap();
    dir
}

#[test]
fn host_exposes_product_json_default_nls_and_context_extension() {
    let root = temp_root("metadata");
    let extensions_dir = root.0.join("extensions");
    let cache_dir = root.0.join("cache");
    let workspace = root.0.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write_compat_extension(&extensions_dir);

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        cache_dir: Some(cache_dir.clone()),
        ..Default::default()
    });
    let timeout = Duration::from_secs(15);
    h.wait_ready(timeout);

    let product_path = find_product_json(&cache_dir)
        .unwrap_or_else(|| panic!("extracted product.json not found under {}", cache_dir.display()));
    let product: Value =
        serde_json::from_str(&fs::read_to_string(&product_path).unwrap()).unwrap();
    assert_eq!(product["applicationName"], json!("bucode"));
    assert_eq!(product["nameLong"], json!("bucode"));
    assert_eq!(product["quality"], json!("stable"));
    assert_eq!(product["version"], json!("1.151.0"));
    assert_eq!(product["serverDataFolderName"], json!(".bucode-server"));
    assert_eq!(product["serverApplicationName"], json!("bucode-server"));
    let commit = product["commit"].as_str().expect("product commit string");
    assert_eq!(commit.len(), 40, "commit: {commit}");

    let init_event = h
        .wait_for(timeout, |event| {
            matches!(event, ExtHostEvent::Message { text, .. } if text.starts_with("compat:init:"))
        })
        .unwrap_or_else(|| panic!("missing compat:init message; events: {:?}", h.events));
    let snapshot: Value = match init_event {
        ExtHostEvent::Message { text, .. } => {
            let json_text = text.strip_prefix("compat:init:").unwrap();
            serde_json::from_str(json_text).expect("compat snapshot JSON")
        }
        other => unreachable!("unexpected event: {other:?}"),
    };
    assert_eq!(snapshot["nlsError"], Value::Null, "snapshot: {snapshot}");
    assert!(
        snapshot["nlsLocale"].as_str().is_some_and(|s| !s.is_empty()),
        "snapshot: {snapshot}"
    );
    assert!(snapshot["nlsUserLocale"].as_str().is_some());
    assert!(snapshot["nlsOsLocale"].as_str().is_some());
    assert!(snapshot["nlsResolvedLanguage"].as_str().is_some());
    assert_eq!(snapshot["nlsDefaultLanguage"], json!("en"));
    assert_eq!(snapshot["nlsAvailableLanguages"], json!(true));

    assert_eq!(snapshot["id"], json!("acme.compat-ext"));
    assert_eq!(snapshot["packageName"], json!("compat-ext"));
    assert_eq!(snapshot["packageVersion"], json!("1.2.3"));
    assert_eq!(snapshot["extensionKind"], json!(1));
    assert_eq!(snapshot["extensionUriScheme"], json!("file"));
    assert_eq!(snapshot["contextPathMatches"], json!(true));
    assert_eq!(snapshot["contextExtensionUriMatches"], json!(true));
    assert_eq!(snapshot["isActiveDuringActivate"], json!(false));
    assert_eq!(snapshot["exportsDuringActivate"], json!(true));
    let ext_path = snapshot["extensionPath"].as_str().expect("extensionPath");
    assert!(Path::new(ext_path).is_dir(), "extensionPath: {ext_path}");
    assert_eq!(snapshot["extensionUriPath"], json!(ext_path));

    assert_eq!(snapshot["product"]["error"], Value::Null);
    assert_eq!(snapshot["product"]["applicationName"], json!("bucode"));
    assert_eq!(snapshot["product"]["commit"], json!(commit));
    assert_eq!(snapshot["product"]["quality"], json!("stable"));
    assert_eq!(snapshot["product"]["version"], json!("1.151.0"));
    assert_eq!(
        snapshot["product"]["serverDataFolderName"],
        json!(".bucode-server")
    );

    assert!(h.host.execute_command("compat.context", 7));
    let result_event = h
        .wait_for(timeout, |event| {
            matches!(event, ExtHostEvent::CommandResult { request_id: 7, .. })
        })
        .unwrap_or_else(|| panic!("missing compat.context result; events: {:?}", h.events));
    match result_event {
        ExtHostEvent::CommandResult {
            ok,
            error,
            result,
            ..
        } => {
            assert!(ok, "compat.context failed: {error:?}");
            let result = result.expect("compat.context result");
            assert_eq!(result["isActiveAfter"], json!(true));
            assert_eq!(result["shimIsActiveAfter"], json!(true));
            assert_eq!(result["exportsValue"], json!("live-api"));
            assert_eq!(result["shimExportsValue"], json!("live-api"));
            assert_eq!(result["activateReturnsSame"], json!(true));
        }
        other => unreachable!("unexpected event: {other:?}"),
    }

    let failed = h.wait_for(Duration::from_millis(200), |event| {
        matches!(event, ExtHostEvent::ExtensionFailed { .. })
    });
    assert!(failed.is_none(), "unexpected activation failure: {failed:?}");
    h.shutdown_and_wait(timeout);
}

fn write_auth_extension(extensions_dir: &Path) {
    let dir = extensions_dir.join("compat-auth");
    fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "name": "compat-auth",
        "publisher": "acme",
        "version": "1.0.0",
        "main": "index.js",
        "activationEvents": ["onStartupFinished"],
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
    const session = await vscode.authentication.getSession('github', ['read:user'], { silent: true });
    const accounts = await vscode.authentication.getAccounts('github');
    snapshot.hasSession = Boolean(session);
    snapshot.id = session && session.id;
    snapshot.accountId = session && session.account && session.account.id;
    snapshot.accountLabel = session && session.account && session.account.label;
    snapshot.scopes = session ? session.scopes.join(',') : null;
    snapshot.tokenMatches = session ? session.accessToken === 'compat-oauth-token' : false;
    snapshot.accounts = accounts.map((account) => account.id + ':' + account.label).join(',');
    snapshot.providerEvent = typeof vscode.authentication.onDidChangeSessions === 'function';
  } catch (err) {
    snapshot.threw = String(err && err.stack ? err.stack : err);
  }
  vscode.window.showInformationMessage('compat-auth:' + JSON.stringify(snapshot));
};

exports.deactivate = function () {};
"#;
    fs::write(dir.join("index.js"), source).unwrap();
}

#[test]
fn github_auth_provider_reads_cached_copilot_session() {
    let root = temp_root("github-auth");
    let extensions_dir = root.0.join("extensions");
    let config_dir = root.0.join("config");
    let cache_dir = root.0.join("cache");
    let workspace = root.0.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(config_dir.join("github-copilot")).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write_auth_extension(&extensions_dir);
    fs::write(
        config_dir.join("github-copilot").join("apps.json"),
        r#"{
  "github.com:Iv1.b507a08c87ecfe98": {
    "oauth_token": "compat-oauth-token",
    "user": "compat-user",
    "scopes": ["read:user", "user:email"]
  }
}
"#,
    )
    .unwrap();

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        cache_dir: Some(cache_dir),
        env: vec![(
            "XDG_CONFIG_HOME".to_string(),
            config_dir.to_string_lossy().into_owned(),
        )],
        ..Default::default()
    });
    let timeout = Duration::from_secs(15);
    h.wait_ready(timeout);

    let message = h
        .wait_for(timeout, |event| {
            matches!(event, ExtHostEvent::Message { text, .. } if text.starts_with("compat-auth:"))
        })
        .unwrap_or_else(|| panic!("missing compat-auth message; events: {:?}", h.events));
    let snapshot: Value = match message {
        ExtHostEvent::Message { text, .. } => {
            serde_json::from_str(text.strip_prefix("compat-auth:").unwrap())
                .expect("compat-auth snapshot JSON")
        }
        other => unreachable!("unexpected event: {other:?}"),
    };
    assert_eq!(snapshot["threw"], Value::Null, "snapshot: {snapshot}");
    assert_eq!(snapshot["hasSession"], json!(true));
    assert_eq!(snapshot["id"], json!("copilot:compat-user"));
    assert_eq!(snapshot["accountId"], json!("compat-user"));
    assert_eq!(snapshot["accountLabel"], json!("compat-user"));
    assert_eq!(snapshot["scopes"], json!("read:user,user:email"));
    assert_eq!(snapshot["tokenMatches"], json!(true));
    assert_eq!(snapshot["accounts"], json!("compat-user:compat-user"));
    assert_eq!(snapshot["providerEvent"], json!(true));
    assert!(
        h.events.iter().all(|event| match event {
            ExtHostEvent::Log { message } | ExtHostEvent::Message { text: message, .. } => {
                !message.contains("compat-oauth-token")
            }
            _ => true,
        }),
        "auth token leaked into host events: {:?}",
        h.events
    );
    h.shutdown_and_wait(timeout);
}

fn write_workbench_patch_extension(extensions_dir: &Path) {
    let dir = extensions_dir.join("workbench-patcher");
    fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "name": "workbench-patcher",
        "publisher": "acme",
        "version": "1.0.0",
        "main": "index.js",
        "activationEvents": ["*"],
        "contributes": {
            "commands": [
                { "command": "fixture.patchWorkbench", "title": "Patch Workbench" }
            ],
            "configuration": {
                "properties": {
                    "fixture.imports": {
                        "type": "array",
                        "default": []
                    },
                    "fixture-default.imports": {
                        "type": "array",
                        "default": []
                    },
                    "fixture-default.statusbar": {
                        "type": "boolean",
                        "default": true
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
const fs = require('fs');
const path = require('path');

const appRoot = vscode.env.appRoot;
const mainFile = require.main && require.main.filename;
const appDir = mainFile ? path.dirname(mainFile) : globalThis._VSCODE_FILE_ROOT;
const viaMain = path.join(appDir, 'vs', 'code', 'electron-browser', 'workbench', 'workbench.html');
const viaFileRoot = path.join(
  String(globalThis._VSCODE_FILE_ROOT || ''),
  'vs', 'code', 'electron-browser', 'workbench', 'workbench.html'
);
const viaAppRoot = path.join(
  appRoot, 'out', 'vs', 'code', 'electron-browser', 'workbench', 'workbench.html'
);

exports.activate = function (context) {
  const cfg = vscode.workspace.getConfiguration('fixture');
  const defaults = vscode.workspace.getConfiguration('fixture-default');
  let product = null;
  try {
    product = JSON.parse(fs.readFileSync(path.join(appRoot, 'product.json'), 'utf8'));
  } catch (err) {
    product = { error: String(err && err.message ? err.message : err) };
  }
  vscode.window.showInformationMessage('workbench-layout:' + JSON.stringify({
    appRoot,
    fileRoot: globalThis._VSCODE_FILE_ROOT,
    mainFile,
    viaMain,
    viaMainExists: fs.existsSync(viaMain),
    viaFileRoot,
    viaFileRootExists: fs.existsSync(viaFileRoot),
    viaAppRoot,
    viaAppRootExists: fs.existsSync(viaAppRoot),
    mainJsExists: fs.existsSync(path.join(appRoot, 'out', 'main.js')),
    product,
    directImports: cfg.imports,
    directImportsIsArray: Array.isArray(cfg.imports),
    defaultImports: defaults.imports,
    defaultImportsIsArray: Array.isArray(defaults.imports),
    defaultStatusbar: defaults.statusbar
  }));
  context.subscriptions.push(vscode.commands.registerCommand('fixture.patchWorkbench', async function () {
    let html = await fs.promises.readFile(viaAppRoot, 'utf8');
    html = html.replace('</head>', '<style>body { color: red; }</style></head>');
    await fs.promises.writeFile(viaAppRoot, html, 'utf8');
    const backupPath = path.join(path.dirname(viaAppRoot), 'workbench.test.bak');
    await fs.promises.writeFile(backupPath, html, 'utf8');
    return { path: viaAppRoot, backup: backupPath };
  }));
};
"#;
    fs::write(dir.join("index.js"), source).unwrap();
}

#[test]
fn host_exposes_private_workbench_app_root_and_direct_config_properties() {
    let root = temp_root("workbench-layout");
    let extensions_dir = root.0.join("extensions");
    let cache_dir = root.0.join("cache");
    let workspace = root.0.join("workspace");
    fs::create_dir_all(&extensions_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write_workbench_patch_extension(&extensions_dir);

    let mut h = HostHarness::start(ExtensionHostOptions {
        extensions_dir: Some(extensions_dir),
        workspace_root: Some(workspace),
        cache_dir: Some(cache_dir.clone()),
        settings: json!({
            "fixture.imports": ["file:///tmp/custom.css"],
        }),
        ..Default::default()
    });
    let timeout = Duration::from_secs(15);
    h.wait_ready(timeout);

    let layout_event = h
        .wait_for(timeout, |event| {
            matches!(event, ExtHostEvent::Message { text, .. } if text.starts_with("workbench-layout:"))
        })
        .unwrap_or_else(|| panic!("missing workbench-layout message; events: {:?}", h.events));
    let snapshot: Value = match layout_event {
        ExtHostEvent::Message { text, .. } => {
            serde_json::from_str(text.strip_prefix("workbench-layout:").unwrap())
                .expect("workbench layout snapshot JSON")
        }
        other => unreachable!("unexpected event: {other:?}"),
    };

    let app_root = snapshot["appRoot"]
        .as_str()
        .expect("env.appRoot should be a string");
    let app_root_path = Path::new(app_root);
    assert!(
        app_root_path.starts_with(&cache_dir),
        "appRoot should live under the private host cache: {app_root}"
    );
    assert_eq!(
        app_root_path.file_name().and_then(|name| name.to_str()),
        Some("app")
    );
    let expected_main = app_root_path
        .join("out")
        .join("bootstrap-fork.js");
    assert_eq!(
        snapshot["mainFile"],
        json!(expected_main.to_string_lossy().into_owned()),
        "snapshot: {snapshot}"
    );
    assert_eq!(
        snapshot["fileRoot"],
        json!(app_root_path.join("out").to_string_lossy().into_owned())
    );
    assert_eq!(snapshot["viaMainExists"], json!(true));
    assert_eq!(snapshot["viaFileRootExists"], json!(true));
    assert_eq!(snapshot["viaAppRootExists"], json!(true));
    assert_eq!(snapshot["viaMain"], snapshot["viaAppRoot"]);
    assert_eq!(snapshot["viaFileRoot"], snapshot["viaAppRoot"]);
    assert_eq!(snapshot["mainJsExists"], json!(true));
    assert_eq!(snapshot["product"]["error"], Value::Null);
    assert_eq!(snapshot["product"]["applicationName"], json!("bucode"));
    assert_eq!(snapshot["product"]["version"], json!("1.151.0"));

    assert_eq!(snapshot["directImportsIsArray"], json!(true));
    assert_eq!(
        snapshot["directImports"],
        json!(["file:///tmp/custom.css"]),
        "direct config property should expose configured imports"
    );
    assert_eq!(snapshot["defaultImportsIsArray"], json!(true));
    assert_eq!(snapshot["defaultImports"], json!([]));
    assert_eq!(snapshot["defaultStatusbar"], json!(true));

    assert!(h.host.execute_command("fixture.patchWorkbench", 31));
    let result_event = h
        .wait_for(timeout, |event| {
            matches!(
                event,
                ExtHostEvent::CommandResult {
                    request_id: 31,
                    ..
                }
            )
        })
        .unwrap_or_else(|| panic!("missing patchWorkbench result; events: {:?}", h.events));
    match result_event {
        ExtHostEvent::CommandResult {
            ok,
            error,
            result,
            ..
        } => {
            assert!(ok, "fixture.patchWorkbench failed: {error:?}");
            let result = result.expect("patchWorkbench result");
            let html_path = app_root_path
                .join("out")
                .join("vs")
                .join("code")
                .join("electron-browser")
                .join("workbench")
                .join("workbench.html");
            assert_eq!(
                result["path"],
                json!(html_path.to_string_lossy().into_owned())
            );
            let html = fs::read_to_string(&html_path).unwrap();
            assert!(html.contains("<style>body { color: red; }</style>"));
            let backup_path = PathBuf::from(result["backup"].as_str().unwrap());
            assert_eq!(backup_path, html_path.with_file_name("workbench.test.bak"));
            assert_eq!(fs::read_to_string(&backup_path).unwrap(), html);
        }
        other => unreachable!("unexpected event: {other:?}"),
    }

    h.shutdown_and_wait(timeout);
}
