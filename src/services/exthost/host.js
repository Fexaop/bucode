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
  documents: new Map(), // key -> { path, languageId, version, text }
  activeKey: null,
  extensions: [],
  commands: new Map(), // id -> { handler, token }
  pendingEdits: new Map(), // requestId -> resolve(ok)
  nextId: 1,
};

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
      const mainRel = typeof manifest.main === 'string' && manifest.main ? manifest.main : 'index.js';
      const mainPath = nodePath.resolve(extensionDir, mainRel);
      const contributedCommands = [];
      const contributions = [];
      const rawCommands = manifest.contributes && Array.isArray(manifest.contributes.commands) ? manifest.contributes.commands : [];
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
      state.extensions.push({
        id,
        name,
        version,
        dir: extensionDir,
        manifest,
        mainRel,
        mainPath,
        activationEvents,
        contributedCommands,
        contributions,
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
    const eager = ext.activationEvents.includes('*') || ext.activationEvents.includes('onStartupFinished');
    if (eager) {
      activateExtension(ext).catch((err) => log(`startup activation error: ${err && err.stack ? err.stack : err}`));
    }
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

  discoverExtensions();

  const extensions = state.extensions.map((ext) => ({
    id: ext.id,
    name: ext.name,
    version: ext.version,
    path: ext.dir,
    main: ext.mainRel,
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
}

function handleUpdateSettings(msg) {
  state.settings = msg.settings && typeof msg.settings === 'object' && !Array.isArray(msg.settings) ? msg.settings : {};
  bridge.dispatch.configurationChanged();
}

function handleAckEdit(msg) {
  const resolve = state.pendingEdits.get(msg.id);
  if (resolve) resolve(msg.ok !== false);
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
