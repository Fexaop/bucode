// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// bucode extension host process (Bun).
//
// Spawned by `src/services/exthost.rs`. Speaks newline-delimited JSON on
// stdin/stdout: the first line is the `init` handshake (extensions dirs,
// workspace root, settings snapshot), after which parent messages drive
// extensions and extension activity is reported back as typed events.
//
// Layout expected for each extension folder:
//   <extensions-dir>/<folder>/package.json   (name, version, main,
//                                             activationEvents,
//                                             contributes.commands)
//   <extensions-dir>/<folder>/<main js file>
//
// Extensions get `require('vscode')` from the embedded shim: the Rust side
// extracts `vscode-shim.js` plus a tiny `node_modules/vscode` package into a
// cache directory and points NODE_PATH at it, so no npm install is needed.

import { createRequire } from 'node:module';
import { pathToFileURL } from 'node:url';
import nodePath from 'node:path';
import os from 'node:os';
import fs from 'node:fs';
import readline from 'node:readline';

const require = createRequire(import.meta.url);

const HOST_DIR =
  import.meta.dir || nodePath.dirname(decodeURIComponent(new URL(import.meta.url).pathname));
const SHIM_PATH = nodePath.join(HOST_DIR, 'vscode-shim.js');

const rawStdoutWrite = process.stdout.write.bind(process.stdout);
const nodeUtil = require('node:util');

function send(event) {
  try {
    rawStdoutWrite(`${JSON.stringify(event)}\n`);
  } catch (_err) {
    // Never let a serialization problem take the host down.
  }
}

function log(message) {
  send({ type: 'log', message: String(message) });
}

// Route extension console output to Output events so it can never corrupt the
// JSON-lines protocol on stdout.
for (const method of ['log', 'info', 'warn', 'error', 'debug']) {
  console[method] = (...args) => {
    let text;
    try {
      text = nodeUtil.format(...args);
    } catch (_err) {
      text = args.map((a) => String(a)).join(' ');
    }
    send({ type: 'output', channel: 'Extension Host', text: `${text}\n` });
  };
}

process.on('uncaughtException', (err) => {
  log(`uncaught exception: ${err && err.stack ? err.stack : err}`);
});
process.on('unhandledRejection', (err) => {
  log(`unhandled rejection: ${err && err.stack ? err.stack : err}`);
});

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

const state = {
  initialized: false,
  extensionsDirs: [],
  workspaceRoot: null,
  settings: {},
  disabledExtensions: new Set(),
  documents: new Map(), // key -> { path, languageId, version, text }
  activeKey: null,
  extensions: [],
  commands: new Map(), // id -> { handler, token }
  providers: [], // { kind, selector, provider, extra, token }
  nextProviderToken: 1,
  pendingEdits: new Map(), // requestId -> resolve(ok)
  pendingPrompts: new Map(), // requestId -> resolve(value)
  nextId: 1,
};

function promptRequest(type, fields) {
  const requestId = state.nextId++;
  return new Promise((resolve) => {
    state.pendingPrompts.set(requestId, resolve);
    send({ type, requestId, ...fields });
  });
}

function keyFor(pathValue) {
  const str = String(pathValue);
  return nodePath.isAbsolute(str) ? nodePath.normalize(str) : str;
}

function snapshotOf(doc) {
  if (!doc) return undefined;
  return { path: doc.path, languageId: doc.languageId, version: doc.version, text: doc.text };
}

function getDocumentSnapshot(pathValue) {
  const doc = state.documents.get(keyFor(pathValue));
  return snapshotOf(doc);
}

function getActiveSnapshot() {
  if (!state.activeKey) return null;
  const doc = state.documents.get(state.activeKey);
  return doc ? snapshotOf(doc) : null;
}

function putDocument(pathValue, languageId, text, version) {
  const key = keyFor(pathValue);
  const existing = state.documents.get(key);
  const doc = {
    path: pathValue === undefined || pathValue === null ? (existing ? existing.path : '') : pathValue,
    languageId: languageId !== undefined ? languageId : existing ? existing.languageId : 'plaintext',
    version: typeof version === 'number' ? version : existing ? existing.version : 1,
    text: text === undefined || text === null ? (existing ? existing.text : '') : String(text),
  };
  state.documents.set(key, doc);
  return doc;
}

// ---------------------------------------------------------------------------
// Bridge installed before the shim/extension code runs
// ---------------------------------------------------------------------------

const bridge = {
  send,
  log,
  nextId() {
    return state.nextId++;
  },
  getSettings() {
    return state.settings;
  },
  getWorkspaceRoot() {
    return state.workspaceRoot;
  },
  getActiveSnapshot,
  getDocument: getDocumentSnapshot,
  getDocuments() {
    return Array.from(state.documents.values()).map(snapshotOf);
  },
  getExtensions() {
    return state.extensions.map((ext) => ({
      id: ext.id,
      name: ext.name,
      displayName: ext.displayName,
      publisher: ext.publisher,
      version: ext.version,
      path: ext.dir,
      main: ext.mainRel,
      packageJSON: ext.manifest,
      active: ext.activated,
      enabled: ext.enabled,
      failed: ext.failed,
    }));
  },
  isExtensionActive(extensionId) {
    const id = String(extensionId).toLowerCase();
    const ext = state.extensions.find((e) => e.id.toLowerCase() === id);
    return Boolean(ext && ext.activated);
  },
  activateExtension(extensionId) {
    const id = String(extensionId).toLowerCase();
    const ext = state.extensions.find((e) => e.id.toLowerCase() === id);
    if (!ext) return Promise.reject(new Error(`extension '${extensionId}' is not installed`));
    if (ext.disabled) return Promise.reject(new Error(`extension '${extensionId}' is disabled`));
    return activateExtension(ext);
  },
  updateSetting(key, value, target) {
    send({ type: 'settingUpdate', key: String(key), value, target });
    return true;
  },
  showDocument(pathValue) {
    if (pathValue === undefined || pathValue === null || pathValue === '') return false;
    send({ type: 'openDocument', path: String(pathValue) });
    return true;
  },
  registerCommand(command, handler, token) {
    state.commands.set(String(command), { handler, token });
  },
  unregisterCommand(command, token) {
    const existing = state.commands.get(String(command));
    if (existing && (!token || existing.token === token)) {
      state.commands.delete(String(command));
    }
  },
  async executeCommand(command, args) {
    const entry = await resolveCommand(String(command));
    if (!entry) {
      throw new Error(`command '${command}' not found`);
    }
    return await entry.handler(...(Array.isArray(args) ? args : []));
  },
  getCommands() {
    return Array.from(state.commands.keys());
  },
  registerProvider(kind, selector, provider, extra) {
    const token = state.nextProviderToken++;
    state.providers.push({
      kind: String(kind),
      selector,
      provider,
      extra: extra && typeof extra === 'object' ? extra : {},
      token,
    });
    return token;
  },
  unregisterProvider(kind, token) {
    state.providers = state.providers.filter(
      (entry) => !(entry.kind === String(kind) && entry.token === token)
    );
  },
  requestEdit(requestId, pathValue, edits) {
    send({ type: 'applyEdits', requestId, path: String(pathValue), edits });
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        if (state.pendingEdits.delete(requestId)) resolve(true);
      }, 500);
      if (timer && typeof timer.unref === 'function') timer.unref();
      state.pendingEdits.set(requestId, (ok) => {
        clearTimeout(timer);
        state.pendingEdits.delete(requestId);
        resolve(Boolean(ok));
      });
    });
  },
  requestQuickPick(items, options) {
    const opts = options && typeof options === 'object' ? options : {};
    return promptRequest('showQuickPick', {
      items: Array.isArray(items) ? items : [],
      title: typeof opts.title === 'string' ? opts.title : null,
      placeholder: typeof opts.placeholder === 'string' ? opts.placeholder : null,
      canPickMany: Boolean(opts.canPickMany),
    });
  },
  requestInputBox(options) {
    const opts = options && typeof options === 'object' ? options : {};
    return promptRequest('showInputBox', {
      title: typeof opts.title === 'string' ? opts.title : null,
      prompt: typeof opts.prompt === 'string' ? opts.prompt : null,
      placeholder: typeof opts.placeholder === 'string' ? opts.placeholder : null,
      value: typeof opts.value === 'string' ? opts.value : '',
      password: Boolean(opts.password),
    });
  },
  dispatch: {
    activeEditorChanged() {},
    configurationChanged() {},
    documentOpened() {},
    documentChanged() {},
    documentSaved() {},
  },
};

globalThis.__bucodeBridge = bridge;

let vscode;
try {
  vscode = require(SHIM_PATH);
} catch (err) {
  send({ type: 'log', message: `failed to load vscode shim: ${err && err.stack ? err.stack : err}` });
  process.exit(1);
}

// ---------------------------------------------------------------------------
// Discovery and activation
// ---------------------------------------------------------------------------

function readManifest(extensionDir) {
  const packagePath = nodePath.join(extensionDir, 'package.json');
  let raw;
  try {
    raw = fs.readFileSync(packagePath, 'utf8');
  } catch (_err) {
    return null;
  }
  if (raw.charCodeAt(0) === 0xfeff) raw = raw.slice(1);
  let manifest;
  try {
    manifest = JSON.parse(raw);
  } catch (err) {
    log(`invalid package.json in ${extensionDir}: ${err && err.message ? err.message : err}`);
    return null;
  }
  if (!manifest || typeof manifest !== 'object') return null;
  // VS Code packages localize labels through package.nls.json (`%key%`).
  try {
    const nlsPath = nodePath.join(extensionDir, 'package.nls.json');
    if (fs.existsSync(nlsPath)) {
      const nlsRaw = fs.readFileSync(nlsPath, 'utf8').replace(/^\uFEFF/, '');
      const nls = JSON.parse(nlsRaw);
      if (nls && typeof nls === 'object') {
        const localize = (value) => {
          if (typeof value !== 'string') return value;
          const match = /^%(.+)%$/.exec(value);
          return match && typeof nls[match[1]] === 'string' ? nls[match[1]] : value;
        };
        if (manifest.contributes) {
          for (const list of ['commands', 'themes', 'iconThemes']) {
            if (Array.isArray(manifest.contributes[list])) {
              for (const item of manifest.contributes[list]) {
                if (item && typeof item.label === 'string') item.label = localize(item.label);
                if (item && typeof item.title === 'string') item.title = localize(item.title);
                if (item && typeof item.category === 'string') item.category = localize(item.category);
              }
            }
          }
        }
        if (typeof manifest.displayName === 'string') manifest.displayName = localize(manifest.displayName);
        if (typeof manifest.description === 'string') manifest.description = localize(manifest.description);
      }
    }
  } catch (_err) {
    // Localization is best-effort; raw labels still work.
  }
  return manifest;
}

function discoverExtensions() {
  const seenDirs = new Set();
  const seenIds = new Set();
  for (const dir of state.extensionsDirs) {
    if (!dir) continue;
    let resolvedDir;
    try {
      resolvedDir = nodePath.resolve(dir);
    } catch (_err) {
      continue;
    }
    if (seenDirs.has(resolvedDir)) continue;
    seenDirs.add(resolvedDir);
    let entries;
    try {
      entries = fs.readdirSync(resolvedDir, { withFileTypes: true });
    } catch (_err) {
      continue; // Optional extensions directory that does not exist yet.
    }
    entries.sort((a, b) => String(a.name).localeCompare(String(b.name)));
    for (const entry of entries) {
      const extensionDir = nodePath.join(resolvedDir, entry.name);
      let isDir = entry.isDirectory();
      if (!isDir && entry.isSymbolicLink()) {
        try {
          isDir = fs.statSync(extensionDir).isDirectory();
        } catch (_err) {
          isDir = false;
        }
      }
      if (!isDir) continue;
      const manifest = readManifest(extensionDir);
      if (!manifest) continue;
      const name = typeof manifest.name === 'string' && manifest.name ? manifest.name : entry.name;
      const publisher = typeof manifest.publisher === 'string' ? manifest.publisher : '';
      const id = publisher ? `${publisher}.${name}` : name;
      if (seenIds.has(id)) continue;
      seenIds.add(id);
      const version = typeof manifest.version === 'string' ? manifest.version : '0.0.0';
      const displayName =
        typeof manifest.displayName === 'string' && manifest.displayName
          ? manifest.displayName
          : name;
      const description = typeof manifest.description === 'string' ? manifest.description : '';
      const iconPath =
        typeof manifest.icon === 'string' && manifest.icon
          ? nodePath.resolve(extensionDir, manifest.icon)
          : undefined;
      const mainRel = typeof manifest.main === 'string' && manifest.main ? manifest.main : 'index.js';
      const mainPath = nodePath.resolve(extensionDir, mainRel);
      const enabled = !state.disabledExtensions.has(id.toLowerCase());
      const contributedCommands = [];
      const contributions = [];
      const rawCommands = enabled && manifest.contributes && Array.isArray(manifest.contributes.commands) ? manifest.contributes.commands : [];
      for (const item of rawCommands) {
        if (!item || typeof item.command !== 'string' || !item.command) continue;
        const title = typeof item.title === 'string' ? item.title : item.command;
        const category = typeof item.category === 'string' ? item.category : undefined;
        const contribution = { command: item.command, title, extension: id };
        if (category) contribution.category = category;
        contributions.push(contribution);
        contributedCommands.push(item.command);
      }
      const activationEvents = Array.isArray(manifest.activationEvents)
        ? manifest.activationEvents.filter((e) => typeof e === 'string')
        : [];
      // Theme and icon-theme contributions are resolved to absolute paths at
      // discovery time so the workbench can apply them without activating the
      // extension's main module.
      const themes = [];
      const rawThemes =
        enabled && manifest.contributes && Array.isArray(manifest.contributes.themes) ? manifest.contributes.themes : [];
      for (const item of rawThemes) {
        if (!item || typeof item.label !== 'string' || typeof item.path !== 'string') continue;
        const label = item.label.trim();
        if (!label || !item.path.trim()) continue;
        const slug = label.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '') || 'theme';
        const stableId =
          typeof item.id === 'string' && item.id.trim() ? item.id.trim() : label;
        const theme = {
          id: `${id}.${stableId.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '') || slug}`,
          label,
          path: nodePath.resolve(extensionDir, item.path),
          extension: id,
        };
        if (typeof item.uiTheme === 'string') theme.uiTheme = item.uiTheme;
        themes.push(theme);
      }
      const iconThemes = [];
      const rawIconThemes =
        enabled && manifest.contributes && Array.isArray(manifest.contributes.iconThemes)
          ? manifest.contributes.iconThemes
          : [];
      for (const item of rawIconThemes) {
        if (!item || typeof item.path !== 'string' || !item.path.trim()) continue;
        const themeId = typeof item.id === 'string' && item.id.trim() ? item.id.trim() : id;
        const label =
          typeof item.label === 'string' && item.label.trim() ? item.label.trim() : themeId;
        iconThemes.push({
          id: themeId,
          label,
          path: nodePath.resolve(extensionDir, item.path),
          extension: id,
        });
      }
      state.extensions.push({
        id,
        name,
        displayName,
        publisher,
        description,
        iconPath,
        enabled,
        version,
        dir: extensionDir,
        manifest,
        mainRel,
        mainPath,
        activationEvents,
        contributedCommands,
        contributions,
        themes,
        iconThemes,
        enabled,
        disabled: !enabled,
        activated: false,
        failed: false,
        activating: null,
        api: undefined,
      });
    }
  }
}

async function loadExtensionModule(mainPath) {
  try {
    return require(mainPath);
  } catch (err) {
    const code = err && err.code;
    const message = String(err && err.message ? err.message : err);
    const looksLikeModuleSyntax =
      code === 'ERR_REQUIRE_ESM' ||
      /Cannot use import statement|Unexpected token 'export'|top-level await/i.test(message);
    if (looksLikeModuleSyntax) {
      return await import(pathToFileURL(mainPath).href);
    }
    throw err;
  }
}

function makeExtensionContext(ext) {
  let shim;
  try {
    shim = require(SHIM_PATH);
  } catch (_err) {
    shim = undefined;
  }
  const Uri = shim && shim.Uri;
  const storageRoot = nodePath.join(os.tmpdir(), 'bucode-exthost', String(ext.id).replace(/[^A-Za-z0-9._-]/g, '_'));
  const makeMemento = () => ({
    _data: new Map(),
    keys() {
      return Array.from(this._data.keys());
    },
    get(key, defaultValue) {
      return this._data.has(key) ? this._data.get(key) : defaultValue;
    },
    update(key, value) {
      if (value === undefined) this._data.delete(key);
      else this._data.set(key, value);
      return Promise.resolve();
    },
    setKeysForSync() {},
  });
  const noopEmitter = () => {
    if (shim && typeof shim.EventEmitter === 'function') {
      const e = new shim.EventEmitter();
      return e.event;
    }
    return undefined;
  };
  return {
    subscriptions: [],
    extensionPath: ext.dir,
    extensionUri: Uri ? Uri.file(ext.dir) : undefined,
    globalState: makeMemento(),
    workspaceState: makeMemento(),
    secrets: {
      get: () => Promise.resolve(undefined),
      store: () => Promise.resolve(),
      delete: () => Promise.resolve(),
      onDidChange: noopEmitter(),
    },
    asAbsolutePath(rel) {
      return nodePath.join(ext.dir, rel);
    },
    extensionMode: 3,
    globalStorageUri: Uri ? Uri.file(storageRoot) : undefined,
    storageUri: Uri ? Uri.file(storageRoot) : undefined,
    logUri: Uri ? Uri.file(storageRoot) : undefined,
    globalStoragePath: storageRoot,
    storagePath: storageRoot,
    logPath: storageRoot,
    environmentVariableCollection: {
      persistent: false,
      description: '',
      replace() {},
      append() {},
      prepend() {},
      get() {},
      delete() {},
      clear() {},
      forEach() {},
      [Symbol.iterator]: function* () {},
    },
  };
}

function activateExtension(ext) {
  if (ext.disabled) return Promise.resolve(undefined);
  if (ext.activated) return Promise.resolve(ext.api);
  if (ext.failed) return Promise.resolve(undefined);
  if (ext.activating) return ext.activating;
  ext.activating = (async () => {
    try {
      if (!fs.existsSync(ext.mainPath)) {
        throw new Error(`main file not found: ${ext.mainRel}`);
      }
      const mod = await loadExtensionModule(ext.mainPath);
      ext.module = mod;
      const activateFn =
        mod && typeof mod.activate === 'function'
          ? mod.activate
          : mod && mod.default && typeof mod.default.activate === 'function'
            ? mod.default.activate
            : undefined;
      if (activateFn) {
        ext.context = ext.context || makeExtensionContext(ext);
        ext.api = await activateFn(ext.context);
      }
      ext.activated = true;
      log(`[${ext.id}] activated`);
    } catch (err) {
      ext.failed = true;
      ext.activated = false;
      log(`[${ext.id}] activation failed: ${err && err.stack ? err.stack : err}`);
    } finally {
      ext.activating = null;
    }
    return ext.api;
  })();
  return ext.activating;
}

function deactivateExtension(ext) {
  if (!ext.activated) return Promise.resolve();
  const deactivateFn =
    ext.module && typeof ext.module.deactivate === 'function'
      ? ext.module.deactivate
      : undefined;
  ext.activated = false;
  if (!deactivateFn) return Promise.resolve();
  return Promise.resolve()
    .then(() => deactivateFn())
    .catch((err) => log(`[${ext.id}] deactivate failed: ${err && err.stack ? err.stack : err}`));
}

async function resolveCommand(command) {
  let entry = state.commands.get(command);
  if (entry) return entry;
  const activationEvent = `onCommand:${command}`;
  const candidates = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      (ext.activationEvents.includes(activationEvent) || ext.contributedCommands.includes(command))
  );
  for (const ext of candidates) {
    await activateExtension(ext);
    entry = state.commands.get(command);
    if (entry) break;
  }
  return state.commands.get(command);
}

function activateStartupExtensions() {
  for (const ext of state.extensions) {
    if (ext.disabled) continue;
    const eager = ext.activationEvents.includes('*') || ext.activationEvents.includes('onStartupFinished');
    if (eager) {
      activateExtension(ext).catch((err) => log(`startup activation error: ${err && err.stack ? err.stack : err}`));
    }
  }
}

async function activateLanguageExtensions(languageId) {
  if (!languageId) return;
  const event = `onLanguage:${languageId}`;
  const candidates = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      ext.activationEvents.includes(event)
  );
  for (const ext of candidates) {
    await activateExtension(ext);
  }
}

// ---------------------------------------------------------------------------
// Parent -> host messages
// ---------------------------------------------------------------------------

function handleInit(msg) {
  if (state.initialized) return;
  state.initialized = true;
  state.extensionsDirs = Array.isArray(msg.extensionsDirs)
    ? msg.extensionsDirs.filter((d) => typeof d === 'string')
    : msg.extensionsDir
      ? [String(msg.extensionsDir)]
      : [];
  state.workspaceRoot = typeof msg.workspaceRoot === 'string' && msg.workspaceRoot ? msg.workspaceRoot : null;
  state.settings = msg.settings && typeof msg.settings === 'object' && !Array.isArray(msg.settings) ? msg.settings : {};
  state.disabledExtensions = new Set(
    (Array.isArray(msg.disabledExtensions) ? msg.disabledExtensions : [])
      .filter((id) => typeof id === 'string')
      .map((id) => id.toLowerCase())
  );

  discoverExtensions();

  const extensions = state.extensions.map((ext) => ({
    id: ext.id,
    name: ext.name,
    displayName: ext.displayName,
    publisher: ext.publisher,
    description: ext.description,
    icon: ext.iconPath,
    version: ext.version,
    path: ext.dir,
    main: ext.mainRel,
    themes: ext.themes,
    iconThemes: ext.iconThemes,
    enabled: ext.enabled,
  }));
  const commands = [];
  for (const ext of state.extensions) {
    for (const contribution of ext.contributions) commands.push(contribution);
  }
  send({ type: 'ready', extensions, commands });

  // Eager activation runs after Ready so a broken startup extension can never
  // delay or prevent discovery/command contributions.
  setImmediate(activateStartupExtensions);
}

function handleExecuteCommand(msg) {
  const requestId = msg.id;
  const command = String(msg.command === undefined || msg.command === null ? '' : msg.command);
  const args = Array.isArray(msg.args) ? msg.args : [];
  resolveCommand(command)
    .then(async (entry) => {
      if (!entry) throw new Error(`command '${command}' not found`);
      const result = await entry.handler(...args);
      const event = { type: 'commandResult', requestId, ok: true };
      if (result !== undefined) {
        try {
          event.result = JSON.parse(JSON.stringify(result));
        } catch (_err) {
          // Non-serializable results are simply omitted.
        }
      }
      send(event);
    })
    .catch((err) => {
      send({
        type: 'commandResult',
        requestId,
        ok: false,
        error: err && err.message ? err.message : String(err === undefined ? 'error' : err),
      });
    });
}

function handleDidOpen(msg) {
  const doc = putDocument(msg.path, msg.languageId, msg.text, msg.version);
  bridge.dispatch.documentOpened(snapshotOf(doc));
  const key = keyFor(msg.path);
  if (state.activeKey === key) {
    bridge.dispatch.activeEditorChanged(snapshotOf(doc));
  }
  activateLanguageExtensions(doc.languageId).catch((err) =>
    log(`onLanguage activation error: ${err && err.stack ? err.stack : err}`)
  );
}

function handleDidChange(msg) {
  const doc = putDocument(msg.path, undefined, msg.text, msg.version);
  bridge.dispatch.documentChanged(snapshotOf(doc));
  const key = keyFor(msg.path);
  if (state.activeKey === key) {
    bridge.dispatch.activeEditorChanged(snapshotOf(doc));
  }
}

function handleDidSave(msg) {
  const existing = state.documents.get(keyFor(msg.path));
  const doc = existing ? snapshotOf(existing) : { path: msg.path, languageId: 'plaintext', version: 1, text: '' };
  bridge.dispatch.documentSaved(doc);
}

function handleSetActiveEditor(msg) {
  const editor = msg.editor;
  if (!editor || !editor.path) {
    state.activeKey = null;
    bridge.dispatch.activeEditorChanged(null);
    return;
  }
  let doc = state.documents.get(keyFor(editor.path));
  if (editor.text !== undefined && editor.text !== null) {
    doc = putDocument(editor.path, editor.languageId, editor.text, editor.version);
  } else if (!doc) {
    doc = putDocument(editor.path, editor.languageId, '', editor.version);
  } else if (editor.languageId !== undefined || editor.version !== undefined) {
    doc = putDocument(editor.path, editor.languageId, doc.text, editor.version);
  }
  state.activeKey = keyFor(editor.path);
  bridge.dispatch.activeEditorChanged(snapshotOf(doc));
  activateLanguageExtensions(doc.languageId).catch((err) =>
    log(`onLanguage activation error: ${err && err.stack ? err.stack : err}`)
  );
}

function handleUpdateSettings(msg) {
  state.settings = msg.settings && typeof msg.settings === 'object' && !Array.isArray(msg.settings) ? msg.settings : {};
  bridge.dispatch.configurationChanged();
}

function handleAckEdit(msg) {
  const resolve = state.pendingEdits.get(msg.id);
  if (resolve) resolve(msg.ok !== false);
}

function handlePromptResult(msg) {
  const resolve = state.pendingPrompts.get(msg.id);
  if (resolve) {
    state.pendingPrompts.delete(msg.id);
    resolve(msg.value === undefined ? null : msg.value);
  }
}

// ---------------------------------------------------------------------------
// Language feature providers
// ---------------------------------------------------------------------------

function selectorMatches(selector, languageId, path) {
  if (!selector || selector === '*') return true;
  if (typeof selector === 'string') return selector === '*' || selector === languageId;
  if (Array.isArray(selector)) {
    return selector.some((item) => selectorMatches(item, languageId, path));
  }
  if (typeof selector === 'object') {
    if (selector.language && selector.language !== '*' && selector.language !== languageId) {
      return false;
    }
    if (selector.scheme && selector.scheme !== 'file') return false;
    if (selector.pattern && path) {
      const pattern = String(selector.pattern).replace(/\\/g, '/');
      const target = String(path).replace(/\\/g, '/');
      let regex = '^';
      for (let i = 0; i < pattern.length; i++) {
        const ch = pattern[i];
        if (ch === '*') {
          if (pattern[i + 1] === '*') {
            i++;
            if (pattern[i + 1] === '/') {
              i++;
              regex += '(?:.*/)?';
            } else {
              regex += '.*';
            }
          } else {
            regex += '[^/]*';
          }
        } else if (ch === '?') {
          regex += '[^/]';
        } else if ('+.^$()|[]{}'.includes(ch)) {
          regex += `\\${ch}`;
        } else {
          regex += ch;
        }
      }
      regex += '$';
      try {
        if (!new RegExp(regex).test(target)) return false;
      } catch (_err) {
        // Ignore malformed patterns.
      }
    }
    return true;
  }
  return false;
}

function normalizePosition(value) {
  if (!value) return { line: 0, character: 0 };
  return {
    line: Number(value.line) || 0,
    character: Number(value.character) || 0,
  };
}

function normalizeRange(value) {
  if (!value) {
    return { start: { line: 0, character: 0 }, end: { line: 0, character: 0 } };
  }
  const start = normalizePosition(value.start || value);
  const end = normalizePosition(value.end || value);
  return { start, end };
}

function uriString(uri) {
  if (!uri) return undefined;
  if (typeof uri === 'string') return uri;
  if (typeof uri.toString === 'function') return uri.toString();
  return String(uri);
}

function normalizeMarkdown(value) {
  if (value === undefined || value === null) return '';
  if (typeof value === 'string') return value;
  if (Array.isArray(value)) {
    return value
      .map((item) => normalizeMarkdown(item))
      .filter((text) => text.length > 0)
      .join('\n\n');
  }
  if (typeof value === 'object' && typeof value.value === 'string') return value.value;
  return String(value);
}

function normalizeTextEdit(edit) {
  if (!edit) return undefined;
  const rangeValue = edit.range || edit.insert || edit.replace;
  if (!rangeValue) return undefined;
  return {
    range: normalizeRange(rangeValue),
    newText: String(edit.newText === undefined || edit.newText === null ? '' : edit.newText),
  };
}

function normalizeCommand(command) {
  if (!command) return undefined;
  if (typeof command === 'string') return { title: command, command };
  const id = command.command === undefined || command.command === null ? '' : String(command.command);
  if (!id) return undefined;
  const out = {
    title: command.title === undefined || command.title === null ? id : String(command.title),
    command: id,
  };
  if (Array.isArray(command.arguments)) out.arguments = command.arguments;
  return out;
}

function normalizeLocation(location) {
  if (!location) return undefined;
  const uri = uriString(location.uri || location.targetUri);
  const range = location.range || location.targetSelectionRange || location.targetRange;
  if (!uri || !range) return undefined;
  return { uri, range: normalizeRange(range) };
}

function normalizeWorkspaceEdit(edit) {
  if (!edit) return undefined;
  const changes = {};
  const add = (uri, range, newText) => {
    const key = uriString(uri);
    if (!key) return;
    if (!changes[key]) changes[key] = [];
    changes[key].push({
      range: normalizeRange(range),
      newText: String(newText === undefined || newText === null ? '' : newText),
    });
  };
  if (typeof edit.entries === 'function') {
    for (const entry of edit.entries()) {
      if (!entry) continue;
      add(entry.uri, { start: entry.start, end: entry.end }, entry.text);
    }
  } else if (edit.changes && typeof edit.changes === 'object') {
    for (const [uri, edits] of Object.entries(edit.changes)) {
      for (const item of Array.isArray(edits) ? edits : []) {
        if (item) add(uri, item.range, item.newText);
      }
    }
  }
  return { changes };
}

function normalizeCompletionItem(item) {
  if (!item) return undefined;
  if (typeof item === 'string') return { label: item };
  const label = item.label === undefined || item.label === null ? '' : String(item.label);
  if (!label) return undefined;
  const out = { label };
  // Extension APIs use VS Code enum values (0-based); LSP kinds are 1-based.
  if (typeof item.kind === 'number') out.kind = item.kind + 1;
  if (item.detail !== undefined && item.detail !== null) out.detail = String(item.detail);
  if (item.documentation !== undefined && item.documentation !== null) {
    out.documentation = normalizeMarkdown(item.documentation);
  }
  if (item.insertText !== undefined && item.insertText !== null) {
    out.insertText =
      typeof item.insertText === 'string'
        ? item.insertText
        : item.insertText.value !== undefined
          ? String(item.insertText.value)
          : String(item.insertText);
  }
  if (item.filterText !== undefined && item.filterText !== null) {
    out.filterText = String(item.filterText);
  }
  if (item.sortText !== undefined && item.sortText !== null) out.sortText = String(item.sortText);
  if (item.preselect !== undefined) out.preselect = Boolean(item.preselect);
  if (item.textEdit) {
    const textEdit = normalizeTextEdit(item.textEdit);
    if (textEdit) out.textEdit = textEdit;
  } else if (item.range) {
    out.textEdit = {
      range: normalizeRange(item.range),
      newText: out.insertText !== undefined ? out.insertText : label,
    };
  }
  if (item.command) {
    const command = normalizeCommand(item.command);
    if (command) out.command = command;
  }
  return out;
}

function normalizeDocumentSymbol(item, uri, container) {
  if (!item) return undefined;
  const name = item.name === undefined || item.name === null ? '' : String(item.name);
  if (!name) return undefined;
  // Extension APIs use VS Code enum values (0-based); LSP kind is 1-based.
  const kind = typeof item.kind === 'number' ? item.kind + 1 : 0;
  const location = item.location;
  if (location) {
    const locUri = uriString(location.uri) || uri;
    const range = location.range || item.range || item.selectionRange;
    if (!locUri || !range) return undefined;
    const out = {
      name,
      kind,
      location: { uri: locUri, range: normalizeRange(range) },
    };
    const containerName = item.containerName || container;
    if (containerName) out.containerName = String(containerName);
    return out;
  }
  const range = item.range || item.selectionRange;
  const selectionRange = item.selectionRange || item.range;
  if (!range || !selectionRange) return undefined;
  const out = {
    name,
    kind,
    range: normalizeRange(range),
    selectionRange: normalizeRange(selectionRange),
  };
  if (item.detail !== undefined && item.detail !== null) out.detail = String(item.detail);
  if (Array.isArray(item.children) && item.children.length > 0) {
    out.children = item.children
      .map((child) => normalizeDocumentSymbol(child, uri, name))
      .filter(Boolean);
  }
  return out;
}

function normalizeCodeAction(item) {
  if (!item) return undefined;
  const title = item.title === undefined || item.title === null ? '' : String(item.title);
  if (!title) return undefined;
  const out = { title };
  if (item.kind !== undefined && item.kind !== null) out.kind = String(item.kind);
  if (item.isPreferred !== undefined) out.isPreferred = Boolean(item.isPreferred);
  if (item.edit) {
    const edit = normalizeWorkspaceEdit(item.edit);
    if (edit) out.edit = edit;
  }
  if (item.command) {
    const command = normalizeCommand(item.command);
    if (command) out.command = command;
  }
  return out;
}

async function handleProvide(msg) {
  const id = msg.id;
  const kind = String(msg.kind || '');
  const params = msg.params && typeof msg.params === 'object' ? msg.params : {};
  try {
    const languageId = params.languageId || 'plaintext';
    await activateLanguageExtensions(languageId);
    const path = params.path;
    const snapshot = {
      path,
      languageId,
      text: params.text === undefined || params.text === null ? '' : String(params.text),
      version: typeof params.version === 'number' ? params.version : 1,
    };
    const doc = new vscode.TextDocument(snapshot);
    const uri = uriString(doc.uri) || (path ? `file://${path}` : undefined);
    const token = new vscode.CancellationTokenSource().token;
    const providerKind = kind === 'prepareRename' ? 'rename' : kind;
    const providers = state.providers.filter(
      (entry) =>
        entry.kind === providerKind && selectorMatches(entry.selector, languageId, path)
    );
    const handled = providers.length > 0;
    let result = null;
    if (kind === 'completion') {
      const position = normalizePosition(params.position);
      const context = params.context && typeof params.context === 'object' ? params.context : {};
      const items = [];
      let isIncomplete = false;
      for (const entry of providers) {
        if (typeof entry.provider.provideCompletionItems !== 'function') continue;
        const value = await entry.provider.provideCompletionItems(doc, position, token, context);
        if (!value) continue;
        const list = Array.isArray(value) ? value : Array.isArray(value.items) ? value.items : [];
        if (value && value.isIncomplete) isIncomplete = true;
        for (const item of list) {
          const normalized = normalizeCompletionItem(item);
          if (normalized) items.push(normalized);
        }
      }
      result = { items, isIncomplete };
    } else if (kind === 'hover') {
      const position = normalizePosition(params.position);
      const parts = [];
      let range;
      for (const entry of providers) {
        if (typeof entry.provider.provideHover !== 'function') continue;
        const value = await entry.provider.provideHover(doc, position, token);
        if (!value) continue;
        const text = normalizeMarkdown(value.contents !== undefined ? value.contents : value);
        if (text.trim()) parts.push(text);
        if (!range && value.range) range = normalizeRange(value.range);
      }
      if (parts.length > 0) {
        result = { contents: { kind: 'markdown', value: parts.join('\n\n') } };
        if (range) result.range = range;
      }
    } else if (kind === 'definition') {
      const position = normalizePosition(params.position);
      const locations = [];
      for (const entry of providers) {
        if (typeof entry.provider.provideDefinition !== 'function') continue;
        const value = await entry.provider.provideDefinition(doc, position, token);
        if (!value) continue;
        const list = Array.isArray(value) ? value : [value];
        for (const item of list) {
          const location = normalizeLocation(item);
          if (location) locations.push(location);
        }
      }
      result = locations;
    } else if (kind === 'references') {
      const position = normalizePosition(params.position);
      const context = params.context && typeof params.context === 'object' ? params.context : {};
      const locations = [];
      for (const entry of providers) {
        if (typeof entry.provider.provideReferences !== 'function') continue;
        const value = await entry.provider.provideReferences(doc, position, context, token);
        if (!value) continue;
        for (const item of Array.isArray(value) ? value : [value]) {
          const location = normalizeLocation(item);
          if (location) locations.push(location);
        }
      }
      result = locations;
    } else if (kind === 'documentSymbol') {
      const symbols = [];
      for (const entry of providers) {
        if (typeof entry.provider.provideDocumentSymbols !== 'function') continue;
        const value = await entry.provider.provideDocumentSymbols(doc, token);
        if (!value) continue;
        for (const item of Array.isArray(value) ? value : [value]) {
          const normalized = normalizeDocumentSymbol(item, uri);
          if (normalized) symbols.push(normalized);
        }
      }
      result = symbols;
    } else if (kind === 'workspaceSymbol') {
      const query = params.query === undefined || params.query === null ? '' : String(params.query);
      const symbols = [];
      for (const entry of providers) {
        if (typeof entry.provider.provideWorkspaceSymbols !== 'function') continue;
        const value = await entry.provider.provideWorkspaceSymbols(query, token);
        if (!value) continue;
        for (const item of Array.isArray(value) ? value : [value]) {
          const normalized = normalizeDocumentSymbol(item, uri);
          if (normalized) symbols.push(normalized);
        }
      }
      result = symbols;
    } else if (kind === 'codeAction') {
      const range = normalizeRange(params.range);
      const context = params.context && typeof params.context === 'object' ? params.context : {};
      const actions = [];
      for (const entry of providers) {
        if (typeof entry.provider.provideCodeActions !== 'function') continue;
        const value = await entry.provider.provideCodeActions(doc, range, context, token);
        if (!value) continue;
        for (const item of Array.isArray(value) ? value : [value]) {
          const normalized = normalizeCodeAction(item);
          if (normalized) actions.push(normalized);
        }
      }
      result = actions;
    } else if (kind === 'formatting') {
      const options = params.options && typeof params.options === 'object' ? params.options : {};
      const edits = [];
      for (const entry of providers) {
        if (typeof entry.provider.provideDocumentFormattingEdits !== 'function') continue;
        const value = await entry.provider.provideDocumentFormattingEdits(doc, options, token);
        if (!value) continue;
        for (const item of Array.isArray(value) ? value : [value]) {
          const normalized = normalizeTextEdit(item);
          if (normalized) edits.push(normalized);
        }
      }
      result = edits;
    } else if (kind === 'prepareRename') {
      const position = normalizePosition(params.position);
      let prepared = null;
      for (const entry of providers) {
        if (typeof entry.provider.prepareRename !== 'function') continue;
        const value = await entry.provider.prepareRename(doc, position, token);
        if (!value) continue;
        if (value.range) {
          prepared = {
            range: normalizeRange(value.range),
            placeholder:
              value.placeholder !== undefined && value.placeholder !== null
                ? String(value.placeholder)
                : undefined,
          };
        } else if (value.start && value.end) {
          prepared = { range: normalizeRange(value) };
        }
        if (prepared) break;
      }
      result = prepared;
    } else if (kind === 'rename') {
      const position = normalizePosition(params.position);
      const newName = params.newName === undefined || params.newName === null ? '' : String(params.newName);
      let edit;
      for (const entry of providers) {
        if (typeof entry.provider.provideRenameEdits !== 'function') continue;
        const value = await entry.provider.provideRenameEdits(doc, position, newName, token);
        if (value) {
          edit = normalizeWorkspaceEdit(value);
          if (edit) break;
        }
      }
      result = edit || { changes: {} };
    }
    send({ type: 'provideResult', id, kind, ok: true, handled, result });
  } catch (err) {
    send({
      type: 'provideResult',
      id,
      kind,
      ok: false,
      handled: true,
      error: err && err.message ? err.message : String(err),
    });
  }
}

function shutdown(code) {
  for (const ext of state.extensions) {
    if (ext.activated) {
      try {
        deactivateExtension(ext);
      } catch (_err) {
        // ignore
      }
    }
  }
  process.exit(code || 0);
}

function handleLine(line) {
  const trimmed = line.trim();
  if (!trimmed) return;
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch (err) {
    log(`invalid message from parent: ${err && err.message ? err.message : err}`);
    return;
  }
  if (!msg || typeof msg !== 'object') return;
  if (!state.initialized && msg.type !== 'init') {
    log(`ignoring '${msg.type}' before init handshake`);
    return;
  }
  try {
    switch (msg.type) {
      case 'init':
        handleInit(msg);
        break;
      case 'executeCommand':
        handleExecuteCommand(msg);
        break;
      case 'didOpen':
        handleDidOpen(msg);
        break;
      case 'didChange':
        handleDidChange(msg);
        break;
      case 'didSave':
        handleDidSave(msg);
        break;
      case 'setActiveEditor':
        handleSetActiveEditor(msg);
        break;
      case 'updateSettings':
        handleUpdateSettings(msg);
        break;
      case 'ackEdit':
        handleAckEdit(msg);
        break;
      case 'promptResult':
        handlePromptResult(msg);
        break;
      case 'provide':
        handleProvide(msg);
        break;
      case 'shutdown':
        shutdown(0);
        break;
      default:
        log(`unknown message type: ${msg.type}`);
        break;
    }
  } catch (err) {
    log(`error handling '${msg.type}': ${err && err.stack ? err.stack : err}`);
  }
}

const input = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
input.on('line', handleLine);
input.on('close', () => shutdown(0));
