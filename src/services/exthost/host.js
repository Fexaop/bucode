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
  configDefaults: {}, // full setting key -> contributed default
  configMeta: {}, // full setting key -> contributed schema/metadata
  languageConfigDefaults: {}, // languageId -> { full key -> default }
  contextKeys: {}, // dynamically set context keys (setContext command)
  problemMatchers: new Map(),
  problemPatterns: new Map(),
  disabledExtensions: new Set(),
  documents: new Map(), // key -> { path, languageId, version, text }
  activeKey: null,
  extensions: [],
  commands: new Map(), // id -> { handler, token }
  pendingEdits: new Map(), // requestId -> resolve(ok)
  pendingRequests: new Map(), // requestId -> { resolve } for ack-based requests
  pendingSettingUpdates: new Map(), // requestId -> { resolve, timer, previousSettings }
  pendingDebug: new Map(), // requestId -> { kind, resolve, reject, timer }
  pendingUi: new Map(), // requestId -> { resolve }
  pendingTasks: new Map(), // requestId -> resolve({ok, error})
  treeProviders: new Map(), // viewId -> { provider, token, elements, nextHandle }
  webviews: new Map(), // panelId -> { fireMessage, fireDispose }
  webviewViewProviders: new Map(), // viewId -> { provider, token, options }
  webviewViews: new Map(), // viewId -> { view, tokenSource, resolved, resolving }
  webviewPanelSerializers: new Map(), // viewType -> token
  customEditorProviders: new Map(), // viewType -> token
  terminalProfileProviders: new Map(), // profile id -> token
  languageProviders: new Map(), // providerId -> { id, kind, selector, provider, token, extra }
  languageConfigurations: new Map(), // languageId -> [{ token, configuration }] registration stack
  chatParticipants: new Map(), // participantId -> { id, participant, token }
  uriHandlerTokens: new Set(), // tokens from window.registerUriHandler
  chatRequests: new Map(), // requestId -> { cancelled, done, source, contentParts }
  chatHistory: new Map(), // participantId -> array of ChatRequestTurn | ChatResponseTurn
  themeKind: 'dark',
  workbench: false,
  envLogLevel: 3,
  sessionId: `bucode-${process.pid}-${Date.now()}`,
  machineId: 'bucode-local',
  nextLanguageProviderId: 1,
  nextWebviewId: 1,
  nextFileSystemWatcherId: 1,
  fileSystemWatchers: new Map(), // watcherId -> { basePath, pattern, ignoreCreate, ignoreChange, ignoreDelete }
  nextId: 1,
  storageDir: null,
  ephemeralStorageDir: null,
  secretEmitters: new Map(), // secrets file path -> Set<EventEmitter>
  startupActivation: null,
};

const LANGUAGE_PROVIDER_TIMEOUT_MS = 8000;

const DEBUG_REQUEST_TIMEOUT_MS = 10000;

function globToRegExp(pattern) {
  let text = String(pattern === undefined || pattern === null ? '' : pattern)
    .replace(/\\/g, '/')
    .replace(/^\.?\//, '');
  if (!text) return /^$/;
  let out = '^';
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (ch === '*') {
      if (text[i + 1] === '*') {
        i++;
        if (text[i + 1] === '/') {
          i++;
          out += '(?:.*/)?';
        } else {
          out += '.*';
        }
      } else {
        out += '[^/]*';
      }
    } else if (ch === '?') {
      out += '[^/]';
    } else if (ch === '{') {
      const close = text.indexOf('}', i + 1);
      if (close > i) {
        const options = text
          .slice(i + 1, close)
          .split(',')
          .map((part) => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
        out += `(?:${options.join('|')})`;
        i = close;
      } else {
        out += '\\{';
      }
    } else if ('+.^$()|[]'.includes(ch)) {
      out += `\\${ch}`;
    } else {
      out += ch;
    }
  }
  out += '$';
  try {
    return new RegExp(out, 'i');
  } catch (_err) {
    return /^.*$/;
  }
}

function normalizeWatcherPath(value) {
  let text = String(value === undefined || value === null ? '' : value).replace(/\\/g, '/');
  if (!text) return '';
  while (text.length > 1 && text.endsWith('/')) text = text.slice(0, -1);
  return text;
}

function watcherGlobSpec(globPattern) {
  let basePath = normalizeWatcherPath(state.workspaceRoot || '');
  let pattern = '';
  if (typeof globPattern === 'string') {
    pattern = globPattern;
  } else if (globPattern && typeof globPattern === 'object') {
    pattern = globPattern.pattern === undefined || globPattern.pattern === null ? '' : String(globPattern.pattern);
    const base = globPattern.baseUri || globPattern.base;
    if (base) {
      let raw;
      if (typeof base === 'string') raw = base;
      else if (typeof base.fsPath === 'string') raw = base.fsPath;
      else if (base.uri && typeof base.uri.fsPath === 'string') raw = base.uri.fsPath;
      else if (typeof base.path === 'string') raw = base.path;
      if (raw) basePath = normalizeWatcherPath(raw);
    }
  }
  pattern = normalizeWatcherPath(pattern);
  if (pattern.startsWith('./')) pattern = pattern.slice(2);
  return { basePath, pattern };
}

function fileWatcherMatches(watcher, pathValue) {
  if (!watcher || !watcher.pattern) return false;
  const full = normalizeWatcherPath(pathValue);
  if (!full) return false;
  const regex = watcher.regex || globToRegExp(watcher.pattern);
  watcher.regex = regex;
  const base = watcher.basePath;
  if (base && full.startsWith(`${base}/`)) {
    const rel = full.slice(base.length + 1);
    if (regex.test(rel)) return true;
  }
  // Absolute patterns (starting with `/`) and patterns without a configured
  // base still get a chance to match the full path.
  if (!base || watcher.pattern.startsWith('/') || full.startsWith('/')) {
    if (regex.test(full)) return true;
  }
  return false;
}

function collectWorkspaceEntries(root) {
  const entries = [];
  const seen = new Set();
  const limit = 20000;
  const walk = (dir, relBase) => {
    if (entries.length >= limit) return;
    let dirents;
    try {
      dirents = fs.readdirSync(dir, { withFileTypes: true });
    } catch (_err) {
      return;
    }
    dirents.sort((a, b) => String(a.name).localeCompare(String(b.name)));
    for (const entry of dirents) {
      if (entries.length >= limit) return;
      const name = String(entry.name);
      if (name === '.git' || name === 'node_modules') continue;
      const rel = relBase ? `${relBase}/${name}` : name;
      const full = nodePath.join(dir, name);
      let isDir = false;
      let isFile = false;
      try {
        isDir = entry.isDirectory();
        isFile = entry.isFile();
        if (entry.isSymbolicLink()) {
          const stat = fs.statSync(full);
          isFile = stat.isFile();
          // Do not follow directory symlinks to avoid cycles.
        }
      } catch (_err) {
        continue;
      }
      if (!isDir && !isFile) continue;
      if (seen.has(rel)) continue;
      seen.add(rel);
      entries.push(rel);
      if (isDir) {
        entries.push(`${rel}/`);
        walk(full, rel);
      }
    }
  };
  walk(root, '');
  return entries;
}

function activateWorkspaceContainsExtensions() {
  if (!state.workspaceRoot) return;
  const candidates = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      ext.activationEvents.some((event) => event.startsWith('workspaceContains:'))
  );
  if (candidates.length === 0) return;
  let entries = null;
  for (const ext of candidates) {
    let matched = false;
    for (const event of ext.activationEvents) {
      if (!event.startsWith('workspaceContains:')) continue;
      const pattern = event.slice('workspaceContains:'.length).trim();
      if (!pattern) continue;
      if (entries === null) entries = collectWorkspaceEntries(state.workspaceRoot);
      const re = globToRegExp(pattern);
      if (entries.some((entry) => re.test(entry))) {
        matched = true;
        break;
      }
    }
    if (matched) {
      activateExtension(ext).catch((err) =>
        log(`workspaceContains activation error: ${err && err.stack ? err.stack : err}`)
      );
    }
  }
}

function eligibleExtensionsForEvents(events) {
  const wanted = Array.isArray(events) ? events.filter((e) => typeof e === 'string' && e) : [];
  if (wanted.length === 0) return [];
  const wantedSet = new Set(wanted);
  return state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      ext.activationEvents.some((event) => wantedSet.has(event))
  );
}

// Run `callback` now if no disabled/inactive extension matches, otherwise
// after all matching extensions finish activating (successfully or not).
function afterActivation(events, callback) {
  const candidates = eligibleExtensionsForEvents(events);
  if (candidates.length === 0) {
    callback();
    return;
  }
  (async () => {
    for (const ext of candidates) {
      try {
        await activateExtension(ext);
      } catch (err) {
        log(`activation event ${events.join(',')} failed for ${ext.id}: ${err && err.message ? err.message : err}`);
      }
    }
  })()
    .catch((err) => log(`activation error: ${err && err.stack ? err.stack : err}`))
    .finally(callback);
}

function debugRequest(requestId, kind, sendMessage) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      const entry = state.pendingDebug.get(requestId);
      if (!entry) return;
      state.pendingDebug.delete(requestId);
      entry.reject(new Error(`debug request '${kind}' timed out`));
    }, DEBUG_REQUEST_TIMEOUT_MS);
    if (timer && typeof timer.unref === 'function') timer.unref();
    state.pendingDebug.set(requestId, { kind, resolve, reject, timer });
    try {
      sendMessage();
    } catch (err) {
      clearTimeout(timer);
      state.pendingDebug.delete(requestId);
      // A failed write must still settle the promise so extensions never hang.
      reject(err instanceof Error ? err : new Error(String(err === undefined ? 'error' : err)));
    }
  });
}

function keyFor(pathValue) {
  const str = String(pathValue);
  return nodePath.isAbsolute(str) ? nodePath.normalize(str) : str;
}

function normalizeSelection(selection) {
  if (!selection || typeof selection !== 'object') return undefined;
  const anchor = selection.anchor || selection.start;
  const active = selection.active || selection.end || anchor;
  if (!anchor || !active) return undefined;
  const pos = (value) => ({
    line: Math.max(0, Math.trunc(Number(value && value.line) || 0)),
    character: Math.max(0, Math.trunc(Number(value && value.character) || 0)),
  });
  return { anchor: pos(anchor), active: pos(active) };
}

function samePosition(a, b) {
  return Boolean(a && b && a.line === b.line && a.character === b.character);
}

function sameSelection(a, b) {
  if (!a || !b) return !a && !b;
  return samePosition(a.anchor, b.anchor) && samePosition(a.active, b.active);
}

function snapshotOf(doc) {
  if (!doc) return undefined;
  const snapshot = {
    path: doc.path,
    languageId: doc.languageId,
    version: doc.version,
    text: doc.text,
  };
  if (doc.selection) snapshot.selection = doc.selection;
  return snapshot;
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

function putDocument(pathValue, languageId, text, version, selection) {
  const key = keyFor(pathValue);
  const existing = state.documents.get(key);
  const doc = {
    path: pathValue === undefined || pathValue === null ? (existing ? existing.path : '') : pathValue,
    languageId: languageId !== undefined ? languageId : existing ? existing.languageId : 'plaintext',
    version: typeof version === 'number' ? version : existing ? existing.version : 1,
    text: text === undefined || text === null ? (existing ? existing.text : '') : String(text),
    selection:
      selection !== undefined
        ? normalizeSelection(selection)
        : existing && existing.selection
          ? existing.selection
          : undefined,
  };
  state.documents.set(key, doc);
  return doc;
}

function requestWithAck(requestId, event, fallback, timeoutMs) {
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      if (!state.pendingRequests.delete(requestId)) return;
      resolve(typeof fallback === 'function' ? fallback() : fallback);
    }, timeoutMs || 2000);
    if (timer && typeof timer.unref === 'function') timer.unref();
    state.pendingRequests.set(requestId, {
      resolve(msg) {
        clearTimeout(timer);
        resolve(msg && typeof msg === 'object' ? msg : { ok: false });
      },
    });
    send(event);
  });
}

// ---------------------------------------------------------------------------
// Tree views and webview panels
// ---------------------------------------------------------------------------

function treeIconToString(iconPath) {
  if (iconPath === undefined || iconPath === null) return undefined;
  if (typeof iconPath === 'string') return iconPath;
  if (typeof iconPath.fsPath === 'string') return iconPath.fsPath;
  if (typeof iconPath.path === 'string') return iconPath.path;
  if (iconPath.dark) {
    const dark = treeIconToString(iconPath.dark);
    if (dark) return dark;
  }
  if (iconPath.light) return treeIconToString(iconPath.light);
  return undefined;
}

function safeJson(value) {
  try {
    return JSON.parse(JSON.stringify(value));
  } catch (_err) {
    return undefined;
  }
}

function treeItemLabel(item) {
  const label = item && item.label;
  if (label && typeof label === 'object') return String(label.label === undefined ? '' : label.label);
  return label === undefined || label === null ? '' : String(label);
}

function registerTreeProvider(viewId, provider, token) {
  const id = String(viewId);
  const old = state.treeProviders.get(id);
  if (old && typeof old.disposeChange === 'function') {
    try {
      old.disposeChange();
    } catch (_err) {
      // ignore
    }
  }
  const entry = {
    provider,
    token,
    elements: new Map(),
    nextHandle: 1,
    disposeChange: null,
  };
  if (provider && typeof provider.onDidChangeTreeData === 'function') {
    try {
      const disposable = provider.onDidChangeTreeData(() => {
        send({ type: 'treeRefresh', viewId: id });
      });
      if (disposable && typeof disposable.dispose === 'function') {
        entry.disposeChange = () => disposable.dispose();
      }
    } catch (_err) {
      // A provider without an event is still valid.
    }
  }
  state.treeProviders.set(id, entry);
  send({ type: 'treeProvider', viewId: id });
}

function unregisterTreeProvider(viewId, token) {
  const id = String(viewId);
  const entry = state.treeProviders.get(id);
  if (!entry) return;
  if (token && entry.token && entry.token !== token) return;
  if (typeof entry.disposeChange === 'function') {
    try {
      entry.disposeChange();
    } catch (_err) {
      // ignore
    }
  }
  state.treeProviders.delete(id);
  send({ type: 'treeRefresh', viewId: id });
}

async function handleGetTreeChildren(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : 0;
  const viewId = String(msg.viewId === undefined || msg.viewId === null ? '' : msg.viewId);
  const parentHandle =
    msg.parent === undefined || msg.parent === null ? null : String(msg.parent);
  let entry = state.treeProviders.get(viewId);
  if (!entry) {
    const candidates = state.extensions.filter(
      (ext) =>
        !ext.disabled &&
        !ext.activated &&
        !ext.failed &&
        (ext.activationEvents.includes(`onView:${viewId}`) ||
          (Array.isArray(ext.views) && ext.views.some((view) => view.id === viewId)))
    );
    for (const ext of candidates) {
      await activateExtension(ext);
      entry = state.treeProviders.get(viewId);
      if (entry) break;
    }
  }
  if (!entry) {
    send({
      type: 'treeChildren',
      requestId,
      viewId,
      parent: parentHandle,
      items: [],
      error: `No tree data provider registered for view '${viewId}'`,
    });
    return;
  }
  try {
    const provider = entry.provider || {};
    const parentElement = parentHandle === null ? undefined : entry.elements.get(parentHandle);
    let children = [];
    if (typeof provider.getChildren === 'function') {
      children = await provider.getChildren(parentElement);
    }
    if (!Array.isArray(children)) children = [];
    const items = [];
    for (const child of children) {
      let item = child;
      if (typeof provider.getTreeItem === 'function') {
        item = await provider.getTreeItem(child);
      }
      if (!item) continue;
      const handle = String(entry.nextHandle++);
      entry.elements.set(handle, child);
      const out = {
        handle,
        label: treeItemLabel(item),
        collapsibleState:
          typeof item.collapsibleState === 'number' ? item.collapsibleState : 0,
      };
      if (item.description !== undefined && item.description !== null) {
        out.description = String(item.description);
      }
      if (item.tooltip !== undefined && item.tooltip !== null) {
        out.tooltip =
          typeof item.tooltip === 'string'
            ? item.tooltip
            : item.tooltip.value !== undefined
              ? String(item.tooltip.value)
              : String(item.tooltip);
      }
      const icon = treeIconToString(item.iconPath);
      if (icon) out.icon = icon;
      if (item.id !== undefined && item.id !== null) out.id = String(item.id);
      if (item.contextValue !== undefined && item.contextValue !== null) {
        out.contextValue = String(item.contextValue);
      }
      if (item.command && typeof item.command === 'object' && typeof item.command.command === 'string') {
        const command = {
          command: item.command.command,
          title:
            typeof item.command.title === 'string' && item.command.title
              ? item.command.title
              : item.command.command,
          arguments: Array.isArray(item.command.arguments)
            ? safeJson(item.command.arguments) || []
            : [],
        };
        out.command = command;
      }
      if (item.resourceUri) {
        const p = item.resourceUri.fsPath || item.resourceUri.path;
        if (p) out.resourceUri = String(p);
      }
      items.push(out);
    }
    send({ type: 'treeChildren', requestId, viewId, parent: parentHandle, items });
  } catch (err) {
    send({
      type: 'treeError',
      requestId,
      viewId,
      error: err && err.message ? err.message : String(err),
    });
  }
}

function disposeWebviewInternal(panelId, notifyParent) {
  const id = String(panelId);
  const entry = state.webviews.get(id);
  if (entry) {
    state.webviews.delete(id);
    if (typeof entry.fireDispose === 'function') {
      try {
        entry.fireDispose();
      } catch (err) {
        log(`webview dispose listener failed: ${err && err.stack ? err.stack : err}`);
      }
    }
  }
  if (notifyParent) {
    send({ type: 'webviewDispose', panelId: id });
  }
}

function handleWebviewMessage(msg) {
  const panelId = String(msg.panelId === undefined || msg.panelId === null ? '' : msg.panelId);
  const entry = state.webviews.get(panelId);
  if (!entry) return;
  if (typeof entry.fireMessage === 'function') {
    try {
      entry.fireMessage(msg.message);
    } catch (err) {
      log(`webview message listener failed: ${err && err.stack ? err.stack : err}`);
    }
  }
}

function handleDisposeWebview(msg) {
  disposeWebviewInternal(String(msg.panelId === undefined || msg.panelId === null ? '' : msg.panelId), false);
}

async function handleResolveWebviewView(msg) {
  const viewId = String(msg.viewId === undefined || msg.viewId === null ? '' : msg.viewId);
  if (!viewId) return;
  let providerEntry = state.webviewViewProviders.get(viewId);
  if (!providerEntry) {
    const candidates = state.extensions.filter(
      (ext) =>
        !ext.disabled &&
        !ext.activated &&
        !ext.failed &&
        (ext.activationEvents.includes(`onView:${viewId}`) ||
          (Array.isArray(ext.views) && ext.views.some((view) => view.id === viewId)))
    );
    for (const ext of candidates) {
      await activateExtension(ext);
      providerEntry = state.webviewViewProviders.get(viewId);
      if (providerEntry) break;
    }
  }
  if (
    !providerEntry ||
    !providerEntry.provider ||
    typeof providerEntry.provider.resolveWebviewView !== 'function'
  ) {
    send({ type: 'webviewViewUpdate', viewId, html: '' });
    return;
  }
  let viewEntry = state.webviewViews.get(viewId);
  if (!viewEntry) {
    if (!vscode || typeof vscode.__createWebviewView !== 'function') {
      send({ type: 'webviewViewUpdate', viewId, html: '' });
      return;
    }
    const tokenSource = new vscode.CancellationTokenSource();
    viewEntry = {
      view: vscode.__createWebviewView(viewId),
      tokenSource,
      resolved: false,
      resolving: null,
    };
    state.webviewViews.set(viewId, viewEntry);
  }
  if (viewEntry.resolved || viewEntry.resolving) return viewEntry.resolving;
  viewEntry.resolving = (async () => {
    try {
      const context = { state: undefined };
      await providerEntry.provider.resolveWebviewView(
        viewEntry.view,
        context,
        viewEntry.tokenSource.token
      );
      viewEntry.resolved = true;
    } catch (err) {
      log(`webview view '${viewId}' resolve failed: ${err && err.stack ? err.stack : err}`);
    } finally {
      viewEntry.resolving = null;
    }
  })();
  return viewEntry.resolving;
}

function handleWebviewViewMessage(msg) {
  const viewId = String(msg.viewId === undefined || msg.viewId === null ? '' : msg.viewId);
  if (!viewId) return;
  if (bridge.dispatch && typeof bridge.dispatch.webviewViewMessage === 'function') {
    bridge.dispatch.webviewViewMessage(viewId, msg.message);
  }
}

function taskCaptureIndex(value) {
  const n = Number(value);
  return Number.isInteger(n) && n > 0 ? n : undefined;
}

function normalizeTaskProblemPattern(raw) {
  if (!raw || typeof raw !== 'object' || typeof raw.regexp !== 'string' || !raw.regexp) {
    return null;
  }
  const pattern = { regexp: raw.regexp };
  for (const key of ['file', 'line', 'column', 'severity', 'message']) {
    const index = taskCaptureIndex(raw[key]);
    if (index !== undefined) pattern[key] = index;
  }
  if (typeof raw.code === 'number') {
    const index = taskCaptureIndex(raw.code);
    if (index !== undefined) pattern.codeIndex = index;
  } else if (typeof raw.code === 'string' && raw.code) {
    pattern.codeLiteral = raw.code;
  }
  if (raw.loop) pattern.loop = true;
  return pattern;
}

function resolveTaskProblemPattern(value) {
  if (typeof value === 'string') {
    const key = value.replace(/^\$/, '').trim();
    const raw = state.problemPatterns.get(key);
    return raw ? normalizeTaskProblemPattern(raw) : null;
  }
  if (Array.isArray(value)) {
    const out = [];
    for (const item of value) {
      const resolved = resolveTaskProblemPattern(item);
      if (Array.isArray(resolved)) out.push(...resolved);
      else if (resolved) out.push(resolved);
    }
    return out;
  }
  return normalizeTaskProblemPattern(value);
}

function normalizeTaskFileLocation(raw, cwd) {
  const root = state.workspaceRoot || '';
  const cwdValue = cwd || root;
  let kind = 'autoDetect';
  let base = root || cwdValue;
  if (typeof raw === 'string' && raw) {
    kind = raw;
  } else if (Array.isArray(raw) && raw.length > 0) {
    kind = typeof raw[0] === 'string' && raw[0] ? raw[0] : 'autoDetect';
    if (typeof raw[1] === 'string' && raw[1]) base = raw[1];
  }
  base = String(base || '')
    .replace(/\$\{(?:workspaceRoot|workspaceFolder)\}/g, root)
    .replace(/\$\{cwd\}/g, cwdValue);
  const out = { kind: String(kind).toLowerCase() };
  if (base) out.base = base;
  return out;
}

function normalizeTaskProblemMatcher(raw, cwd) {
  if (!raw || typeof raw !== 'object') return null;
  const resolved = resolveTaskProblemPattern(raw.pattern);
  const patterns = Array.isArray(resolved) ? resolved : resolved ? [resolved] : [];
  if (patterns.length === 0) return null;
  const name = typeof raw.name === 'string' ? raw.name.replace(/^\$/, '').trim() : '';
  const owner =
    typeof raw.owner === 'string' && raw.owner
      ? raw.owner
      : typeof raw.source === 'string' && raw.source
        ? raw.source
        : name || 'task';
  const out = {
    name: name || owner,
    owner,
    fileLocation: normalizeTaskFileLocation(raw.fileLocation, cwd),
    pattern: patterns,
  };
  if (typeof raw.source === 'string' && raw.source) out.source = raw.source;
  if (typeof raw.severity === 'string' && raw.severity) out.severity = raw.severity;
  if (raw.background && typeof raw.background === 'object') {
    const begins = typeof raw.background.beginsPattern === 'string' ? raw.background.beginsPattern : '';
    const ends = typeof raw.background.endsPattern === 'string' ? raw.background.endsPattern : '';
    if (begins || ends) {
      out.background = {
        beginsPattern: begins,
        endsPattern: ends,
        activeOnStart: Boolean(raw.background.activeOnStart),
      };
    }
  }
  return out;
}

// ---------------------------------------------------------------------------
// Language feature providers
// ---------------------------------------------------------------------------

function lspPosition(position) {
  return {
    line: Math.max(0, Math.trunc(Number(position && position.line) || 0)),
    character: Math.max(0, Math.trunc(Number(position && position.character) || 0)),
  };
}

function lspRange(range) {
  const source = range || {};
  return { start: lspPosition(source.start), end: lspPosition(source.end) };
}

function uriString(uri) {
  if (!uri) return '';
  if (typeof uri === 'string') return uri;
  if (typeof uri.toString === 'function') return uri.toString();
  if (typeof uri.fsPath === 'string') return `file://${uri.fsPath}`;
  return String(uri);
}

function markdownText(value) {
  if (value === undefined || value === null) return '';
  if (typeof value === 'string') return value;
  if (typeof value.value === 'string') {
    if (value.language && typeof value.language === 'string' && !value.value.includes('```')) {
      return `\`\`\`${value.language}\n${value.value}\n\`\`\``;
    }
    return value.value;
  }
  try {
    return JSON.stringify(value);
  } catch (_err) {
    return String(value);
  }
}

function normalizeCompletionItem(item) {
  if (item === undefined || item === null) return null;
  if (typeof item === 'string') return { label: item, detail: '' };
  if (typeof item !== 'object') return null;
  let label = item.label;
  if (label && typeof label === 'object') label = label.label;
  label = label === undefined || label === null ? '' : String(label);
  if (!label) return null;
  const out = { label, detail: item.detail === undefined || item.detail === null ? '' : String(item.detail) };
  if (item.kind !== undefined && item.kind !== null) {
    const kind = Number(item.kind);
    // vscode.CompletionItemKind is 0-based; LSP/Lucide labels are 1-based.
    if (Number.isFinite(kind)) out.kind = Math.trunc(kind) + 1;
  }
  if (item.documentation !== undefined && item.documentation !== null) {
    const doc = markdownText(item.documentation);
    if (doc) out.documentation = doc;
  }
  let insertText = item.insertText;
  if (insertText && typeof insertText === 'object' && typeof insertText.value === 'string') {
    insertText = insertText.value;
  }
  if (typeof insertText === 'string' && insertText.length > 0) out.insertText = insertText;
  if (typeof item.filterText === 'string' && item.filterText) out.filterText = item.filterText;
  if (item.textEdit && typeof item.textEdit === 'object') {
    const te = item.textEdit;
    const range = te.range || te.insert;
    if (range && te.newText !== undefined && te.newText !== null) {
      out.textEdit = { range: lspRange(range), newText: String(te.newText) };
    }
  } else if (item.range && typeof insertText === 'string') {
    out.textEdit = { range: lspRange(item.range), newText: insertText };
  }
  return out;
}

function flattenResults(results) {
  const out = [];
  for (const result of results) {
    if (result === undefined || result === null) continue;
    if (Array.isArray(result)) {
      for (const item of result) out.push(item);
    } else {
      out.push(result);
    }
  }
  return out;
}

function normalizeHoverResult(results) {
  for (const result of results) {
    if (!result) continue;
    const raw = result.contents !== undefined ? result.contents : result;
    let text;
    if (Array.isArray(raw)) {
      text = raw.map(markdownText).filter((part) => part && part.trim()).join('\n\n');
    } else {
      text = markdownText(raw);
    }
    if (text && text.trim()) return { contents: { kind: 'markdown', value: text } };
  }
  return { contents: { kind: 'markdown', value: '' } };
}

function normalizeLocation(value) {
  if (!value || typeof value !== 'object') return null;
  const uri = value.uri || value.targetUri;
  const range = value.range || value.targetSelectionRange || value.targetRange;
  if (!uri || !range) return null;
  const uriText = uriString(uri);
  if (!uriText) return null;
  return { uri: uriText, range: lspRange(range) };
}

function normalizeDocumentSymbol(value) {
  if (!value || typeof value !== 'object') return null;
  const name = value.name === undefined || value.name === null ? '' : String(value.name);
  if (!name) return null;
  const kind = Number(value.kind);
  // vscode.SymbolKind is 0-based; LSP symbol kinds are 1-based.
  const out = { name, kind: Number.isFinite(kind) ? Math.trunc(kind) + 1 : 0 };
  if (value.detail !== undefined && value.detail !== null) out.detail = String(value.detail);
  if (value.location && value.location.uri && value.location.range) {
    out.location = {
      uri: uriString(value.location.uri),
      range: lspRange(value.location.range),
    };
    if (value.containerName !== undefined && value.containerName !== null) {
      out.containerName = String(value.containerName);
    }
    return out;
  }
  if (!value.range || !value.selectionRange) return null;
  out.range = lspRange(value.range);
  out.selectionRange = lspRange(value.selectionRange);
  if (Array.isArray(value.children) && value.children.length > 0) {
    out.children = value.children
      .map(normalizeDocumentSymbol)
      .filter((child) => child !== null);
  }
  return out;
}

function normalizeWorkspaceEdit(edit) {
  if (!edit || typeof edit !== 'object') return undefined;
  if (typeof edit.entries === 'function') {
    const changes = {};
    for (const entry of edit.entries()) {
      if (!entry || typeof entry !== 'object') continue;
      const uri = uriString(entry.uri);
      if (!uri) continue;
      let range;
      if (entry.range) range = entry.range;
      else if (entry.start && entry.end) range = { start: entry.start, end: entry.end };
      if (!range) continue;
      if (!changes[uri]) changes[uri] = [];
      changes[uri].push({
        range: lspRange(range),
        newText: String(entry.text !== undefined ? entry.text : entry.newText !== undefined ? entry.newText : ''),
      });
    }
    return { changes };
  }
  if (edit.changes || edit.documentChanges) return edit;
  return undefined;
}

function normalizeCodeAction(action) {
  if (!action || typeof action !== 'object') return null;
  const title = action.title === undefined || action.title === null ? '' : String(action.title);
  if (!title) return null;
  const out = { title };
  if (action.kind !== undefined && action.kind !== null) {
    out.kind = typeof action.kind === 'object' && action.kind.value !== undefined
      ? String(action.kind.value)
      : String(action.kind);
  }
  if (action.isPreferred) out.isPreferred = true;
  if (action.edit) {
    const edit = normalizeWorkspaceEdit(action.edit);
    if (edit) out.edit = edit;
  }
  if (action.command) {
    if (typeof action.command === 'string') {
      out.command = action.command;
      if (Array.isArray(action.arguments)) out.arguments = action.arguments;
    } else if (typeof action.command === 'object' && action.command.command) {
      out.command = {
        command: String(action.command.command),
        arguments: Array.isArray(action.command.arguments) ? action.command.arguments : [],
      };
    }
  }
  if (!out.edit && !out.command) return null;
  return out;
}

function normalizeProviderContents(value) {
  if (value === undefined || value === null) return '';
  if (typeof value === 'string') return value;
  if (typeof value === 'object' && typeof value.value === 'string') return value.value;
  const text = markdownText(value);
  return text === undefined || text === null ? '' : String(text);
}

function normalizeInlineCompletionItem(item) {
  if (item === undefined || item === null) return null;
  if (typeof item === 'string') return { insertText: item };
  if (typeof item !== 'object') return null;
  let insertText = item.insertText;
  let snippet = false;
  if (insertText && typeof insertText === 'object' && typeof insertText.value === 'string') {
    insertText = insertText.value;
    snippet = true;
  }
  if (typeof insertText !== 'string') return null;
  const out = { insertText };
  if (snippet) out.snippet = true;
  if (typeof item.filterText === 'string') out.filterText = item.filterText;
  if (item.range && typeof item.range === 'object') {
    out.range = lspRange(item.range);
  }
  if (item.command) {
    if (typeof item.command === 'string') {
      out.command = { command: item.command };
    } else if (typeof item.command === 'object' && item.command.command) {
      const command = { command: String(item.command.command) };
      if (typeof item.command.title === 'string') command.title = item.command.title;
      if (Array.isArray(item.command.arguments)) command.arguments = item.command.arguments;
      out.command = command;
    }
  }
  if (typeof item.completeBracketPairs === 'boolean') {
    out.completeBracketPairs = item.completeBracketPairs;
  }
  return out;
}

function safeCommand(value) {
  if (!value) return undefined;
  if (typeof value === 'string') {
    return { title: value, command: value, arguments: [] };
  }
  if (typeof value !== 'object') return undefined;
  const id = value.command === undefined || value.command === null ? '' : String(value.command);
  if (!id) return undefined;
  const title =
    value.title === undefined || value.title === null || value.title === ''
      ? id
      : String(value.title);
  const out = { title, command: id };
  if (Array.isArray(value.arguments)) {
    out.arguments = safeJson(value.arguments) || [];
  }
  if (value.tooltip !== undefined && value.tooltip !== null) {
    const tip = markdownText(value.tooltip);
    if (tip) out.tooltip = tip;
  }
  return out;
}

function normalizeDocumentHighlight(value) {
  if (!value || typeof value !== 'object' || !value.range) return null;
  const kind = Number(value.kind);
  return {
    range: lspRange(value.range),
    // vscode.DocumentHighlightKind is 0-based; LSP is 1-based.
    kind: (Number.isFinite(kind) ? Math.max(0, Math.trunc(kind)) : 0) + 1,
  };
}

function normalizeSignatureHelpResult(value) {
  const candidates = Array.isArray(value) ? value : [value];
  for (const result of candidates) {
    if (!result || typeof result !== 'object') continue;
    const rawSignatures = Array.isArray(result.signatures) ? result.signatures : [];
    if (rawSignatures.length === 0) continue;
    const signatures = [];
    for (const raw of rawSignatures) {
      if (!raw || typeof raw !== 'object') continue;
      const label = raw.label === undefined || raw.label === null ? '' : String(raw.label);
      if (!label) continue;
      const sig = { label };
      const documentation = normalizeProviderContents(raw.documentation);
      if (documentation) sig.documentation = documentation;
      sig.parameters = (Array.isArray(raw.parameters) ? raw.parameters : []).map((param) => {
        if (!param) return { label: '' };
        const rawLabel = typeof param === 'object' ? param.label : param;
        let paramLabel;
        if (Array.isArray(rawLabel) && rawLabel.length === 2) {
          paramLabel = [Number(rawLabel[0]) || 0, Number(rawLabel[1]) || 0];
        } else {
          paramLabel = rawLabel === undefined || rawLabel === null ? '' : String(rawLabel);
        }
        const out = { label: paramLabel };
        const pdoc = normalizeProviderContents(
          typeof param === 'object' ? param.documentation : undefined
        );
        if (pdoc) out.documentation = pdoc;
        return out;
      });
      if (raw.activeParameter !== undefined && raw.activeParameter !== null) {
        const active = Number(raw.activeParameter);
        if (Number.isFinite(active)) sig.activeParameter = Math.trunc(active);
      }
      signatures.push(sig);
    }
    if (signatures.length === 0) continue;
    let activeSignature = Number(result.activeSignature);
    if (!Number.isFinite(activeSignature) || activeSignature < 0 || activeSignature >= signatures.length) {
      activeSignature = 0;
    }
    let activeParameter = Number(result.activeParameter);
    if (!Number.isFinite(activeParameter) || activeParameter < 0) activeParameter = 0;
    return {
      signatures,
      activeSignature: Math.trunc(activeSignature),
      activeParameter: Math.trunc(activeParameter),
    };
  }
  return null;
}

function normalizeInlayHintLabel(label) {
  if (typeof label === 'string') return label;
  if (Array.isArray(label)) {
    return label
      .map((part) => {
        if (typeof part === 'string') return part;
        if (part && typeof part === 'object' && part.value !== undefined && part.value !== null) {
          return String(part.value);
        }
        return '';
      })
      .join('');
  }
  if (label && typeof label === 'object' && label.value !== undefined && label.value !== null) {
    return String(label.value);
  }
  return label === undefined || label === null ? '' : String(label);
}

function inlayHintLabelText(label) {
  return normalizeInlayHintLabel(label);
}

function normalizeInlayHint(value) {
  if (!value || typeof value !== 'object' || !value.position) return null;
  const label = normalizeInlayHintLabel(value.label);
  if (!label) return null;
  const out = {
    position: lspPosition(value.position),
    label,
  };
  if (value.kind !== undefined && value.kind !== null) {
    const kind = Number(value.kind);
    if (Number.isFinite(kind)) out.kind = Math.trunc(kind);
  }
  if (value.tooltip !== undefined && value.tooltip !== null) {
    const tooltip = normalizeProviderContents(value.tooltip);
    if (tooltip) out.tooltip = tooltip;
  }
  if (value.paddingLeft !== undefined) out.paddingLeft = Boolean(value.paddingLeft);
  if (value.paddingRight !== undefined) out.paddingRight = Boolean(value.paddingRight);
  if (Array.isArray(value.textEdits)) {
    const edits = value.textEdits
      .filter((edit) => edit && edit.range && edit.newText !== undefined)
      .map((edit) => ({ range: lspRange(edit.range), newText: String(edit.newText) }));
    if (edits.length > 0) out.textEdits = edits;
  }
  const command = safeCommand(value.command);
  if (command) out.command = command;
  return out;
}

function normalizeInlayHintsResult(value) {
  const out = [];
  const visit = (entry) => {
    if (out.length >= 10000) return;
    if (entry === undefined || entry === null) return;
    if (Array.isArray(entry)) {
      for (const item of entry) visit(item);
      return;
    }
    if (typeof entry === 'object' && !entry.position && Array.isArray(entry.hints)) {
      for (const item of entry.hints) visit(item);
      return;
    }
    const hint = normalizeInlayHint(entry);
    if (hint) out.push(hint);
  };
  visit(value);
  return out;
}

function normalizeCodeLens(value) {
  if (!value || typeof value !== 'object' || !value.range) return null;
  const out = { range: lspRange(value.range) };
  const command = safeCommand(value.command);
  if (command) out.command = command;
  return out;
}

function normalizeCodeLensItem(value) {
  return normalizeCodeLens(value);
}

function normalizeDocumentLink(value) {
  if (!value || typeof value !== 'object' || !value.range) return null;
  const out = { range: lspRange(value.range) };
  if (value.target !== undefined && value.target !== null) {
    const target = uriString(value.target);
    if (target) out.target = target;
  }
  if (value.tooltip !== undefined && value.tooltip !== null) {
    const tooltip = normalizeProviderContents(value.tooltip);
    if (tooltip) out.tooltip = tooltip;
  }
  return out;
}

function foldingRangeKindText(kind) {
  if (kind === undefined || kind === null) return undefined;
  if (typeof kind === 'object' && kind.value !== undefined) return String(kind.value);
  if (typeof kind === 'string') return kind;
  const numeric = Number(kind);
  if (numeric === 1) return 'comment';
  if (numeric === 2) return 'imports';
  if (numeric === 3) return 'region';
  return String(kind);
}

function normalizeFoldingRange(value) {
  if (!value || typeof value !== 'object') return null;
  const start = Number(value.start);
  const end = Number(value.end);
  if (!Number.isFinite(start) || !Number.isFinite(end)) return null;
  const out = {
    startLine: Math.max(0, Math.trunc(start)),
    endLine: Math.max(0, Math.trunc(end)),
  };
  const kind = foldingRangeKindText(value.kind);
  if (kind) out.kind = kind;
  if (value.collapsedText !== undefined && value.collapsedText !== null) {
    out.collapsedText = String(value.collapsedText);
  }
  return out;
}

function normalizeSelectionRangeNode(node) {
  if (!node || typeof node !== 'object') return null;
  let range = node.range;
  if (!range && node.start && node.end) range = node;
  if (!range) return null;
  const out = { range: lspRange(range) };
  if (node.parent) {
    const parent = normalizeSelectionRangeNode(node.parent);
    if (parent) out.parent = parent;
  }
  return out;
}

function normalizeWorkspaceSymbol(value) {
  if (!value || typeof value !== 'object') return null;
  const name = value.name === undefined || value.name === null ? '' : String(value.name);
  if (!name) return null;
  const kind = Number(value.kind);
  const out = { name, kind: Number.isFinite(kind) ? Math.trunc(kind) + 1 : 0 };
  if (value.detail !== undefined && value.detail !== null) out.detail = String(value.detail);
  if (value.containerName !== undefined && value.containerName !== null) {
    out.containerName = String(value.containerName);
  }
  const location = normalizeLocation(value.location);
  if (location) out.location = location;
  return out;
}

function normalizeCallHierarchyItem(value) {
  if (!value || typeof value !== 'object') return null;
  const name = value.name === undefined || value.name === null ? '' : String(value.name);
  if (!name) return null;
  const uri = uriString(value.uri);
  const range = value.range;
  const selectionRange = value.selectionRange || value.range;
  if (!uri || !range || !selectionRange) return null;
  const kind = Number(value.kind);
  const out = {
    name,
    kind: Number.isFinite(kind) ? Math.trunc(kind) + 1 : 0,
    uri,
    range: lspRange(range),
    selectionRange: lspRange(selectionRange),
  };
  if (value.detail !== undefined && value.detail !== null) out.detail = String(value.detail);
  if (Array.isArray(value.tags) && value.tags.length > 0) out.tags = value.tags;
  return out;
}

function normalizeSemanticTokensResult(results) {
  for (const result of results) {
    if (result === undefined || result === null) continue;
    let data;
    let resultId;
    if (Array.isArray(result)) {
      data = result;
    } else if (typeof result === 'object') {
      if (result.data !== undefined && result.data !== null) data = result.data;
      else if (result instanceof Uint32Array) data = result;
      if (result.resultId !== undefined && result.resultId !== null) resultId = String(result.resultId);
    } else if (ArrayBuffer.isView(result)) {
      data = result;
    }
    if (data === undefined) continue;
    const out = { data: Array.from(data, (n) => Number(n) || 0) };
    if (resultId !== undefined) out.resultId = resultId;
    return out;
  }
  return null;
}

function normalizeColorInformation(value) {
  if (!value || typeof value !== 'object' || !value.range || !value.color) return null;
  const c = value.color;
  return {
    range: lspRange(value.range),
    color: {
      red: Number(c.red) || 0,
      green: Number(c.green) || 0,
      blue: Number(c.blue) || 0,
      alpha: Number(c.alpha) || 0,
    },
  };
}

function normalizeColorPresentationResult(value) {
  if (!value || typeof value !== 'object') return null;
  const label = value.label === undefined || value.label === null ? '' : String(value.label);
  const out = { label };
  if (value.textEdit && value.textEdit.range && value.textEdit.newText !== undefined) {
    out.textEdit = {
      range: lspRange(value.textEdit.range),
      newText: String(value.textEdit.newText),
    };
  }
  if (Array.isArray(value.additionalTextEdits)) {
    const edits = value.additionalTextEdits
      .filter((edit) => edit && edit.range && edit.newText !== undefined)
      .map((edit) => ({ range: lspRange(edit.range), newText: String(edit.newText) }));
    if (edits.length > 0) out.additionalTextEdits = edits;
  }
  return out;
}

function normalizeLinkedEditingRangeResult(results) {
  for (const result of results) {
    if (!result || typeof result !== 'object') continue;
    const ranges = (Array.isArray(result.ranges) ? result.ranges : [])
      .filter((range) => range && range.start && range.end)
      .map((range) => lspRange(range));
    if (ranges.length === 0) continue;
    const out = { ranges };
    const pattern = result.wordPattern;
    if (pattern instanceof RegExp) out.wordPattern = pattern.source;
    else if (typeof pattern === 'string' && pattern) out.wordPattern = pattern;
    return out;
  }
  return null;
}

function decodeSemanticTokensResult(result, legend) {
  const tokenTypes = legend && Array.isArray(legend.tokenTypes) ? legend.tokenTypes : [];
  const tokenModifiers = legend && Array.isArray(legend.tokenModifiers) ? legend.tokenModifiers : [];
  const source = result && typeof result === 'object' && result.data !== undefined ? result.data : result;
  let data;
  if (Array.isArray(source)) data = source;
  else if (ArrayBuffer.isView(source)) data = Array.from(source);
  else if (source && typeof source.length === 'number' && typeof source !== 'string') data = Array.from(source);
  else return [];
  const out = [];
  let line = 0;
  let start = 0;
  const max = data.length - (data.length % 5);
  for (let i = 0; i < max; i += 5) {
    const deltaLine = Number(data[i]) || 0;
    const deltaStart = Number(data[i + 1]) || 0;
    const length = Number(data[i + 2]) || 0;
    const typeIndex = Number(data[i + 3]) || 0;
    const modifierMask = Number(data[i + 4]) >>> 0;
    line += deltaLine;
    start = deltaLine === 0 ? start + deltaStart : deltaStart;
    const tokenType =
      tokenTypes[typeIndex] !== undefined ? String(tokenTypes[typeIndex]) : undefined;
    if (!tokenType || length <= 0) continue;
    const modifiers = [];
    for (let bit = 0; bit < tokenModifiers.length && bit < 31; bit++) {
      if ((modifierMask & (1 << bit)) !== 0) modifiers.push(String(tokenModifiers[bit]));
    }
    out.push({ line, start, length, type: tokenType, modifiers });
    if (out.length >= 100000) break;
  }
  return out;
}

function normalizeLanguageResult(kind, results) {
  const flat = flattenResults(results);
  switch (kind) {
    case 'inlineCompletion': {
      const items = [];
      for (const result of results) {
        if (!result) continue;
        let rawItems;
        if (Array.isArray(result)) rawItems = result;
        else if (result.items && Array.isArray(result.items)) rawItems = result.items;
        else rawItems = [result];
        for (const raw of rawItems) {
          const item = normalizeInlineCompletionItem(raw);
          if (item) items.push(item);
        }
      }
      return items;
    }
    case 'completion': {
      const rawItems = [];
      let isIncomplete = false;
      for (const result of results) {
        if (!result) continue;
        if (Array.isArray(result)) rawItems.push(...result);
        else if (result.items && Array.isArray(result.items)) {
          rawItems.push(...result.items);
          if (result.isIncomplete) isIncomplete = true;
        } else rawItems.push(result);
      }
      return {
        items: rawItems.map(normalizeCompletionItem).filter((item) => item !== null),
        isIncomplete,
      };
    }
    case 'hover':
      return normalizeHoverResult(results);
    case 'definition':
    case 'references':
      return flat.map(normalizeLocation).filter((item) => item !== null);
    case 'documentSymbol':
      return flat.map(normalizeDocumentSymbol).filter((item) => item !== null);
    case 'documentHighlight':
      return flat.map(normalizeDocumentHighlight).filter((item) => item !== null);
    case 'signatureHelp':
      return normalizeSignatureHelpResult(results);
    case 'inlayHints':
      return flat.map(normalizeInlayHint).filter((item) => item !== null);
    case 'inlayHint':
      return { hints: normalizeInlayHintsResult(results) };
    case 'codeLens':
      return flat.map(normalizeCodeLens).filter((item) => item !== null);
    case 'documentLink':
      return flat.map(normalizeDocumentLink).filter((item) => item !== null);
    case 'foldingRange':
      return flat.map(normalizeFoldingRange).filter((item) => item !== null);
    case 'selectionRange':
      return flat.map(normalizeSelectionRangeNode).filter((item) => item !== null);
    case 'workspaceSymbol':
      return flat.map(normalizeWorkspaceSymbol).filter((item) => item !== null);
    case 'callHierarchy':
    case 'prepareCallHierarchy':
      return flat.map(normalizeCallHierarchyItem).filter((item) => item !== null);
    case 'documentSemanticTokens':
    case 'documentRangeSemanticTokens':
      return normalizeSemanticTokensResult(results);
    case 'semanticTokens': {
      const tokens = [];
      for (const result of results) {
        const list = Array.isArray(result) ? result : result && Array.isArray(result.tokens) ? result.tokens : [];
        for (const token of list) {
          if (!token || typeof token !== 'object') continue;
          tokens.push(token);
          if (tokens.length >= 100000) break;
        }
        if (tokens.length >= 100000) break;
      }
      return { tokens };
    }
    case 'documentColor':
      return flat.map(normalizeColorInformation).filter((item) => item !== null);
    case 'colorPresentation':
      return flat.map(normalizeColorPresentationResult).filter((item) => item !== null);
    case 'linkedEditingRange':
      return normalizeLinkedEditingRangeResult(results);
    case 'formatting':
    case 'rangeFormatting':
    case 'onTypeFormatting':
      return flat
        .filter((edit) => edit && edit.range && edit.newText !== undefined)
        .map((edit) => ({ range: lspRange(edit.range), newText: String(edit.newText) }));
    case 'codeAction':
      return flat.map(normalizeCodeAction).filter((item) => item !== null);
    case 'rename':
      for (const result of results) {
        const edit = normalizeWorkspaceEdit(result);
        if (edit) return edit;
      }
      return { changes: {} };
    default:
      return null;
  }
}

function vscodeRangeFromLsp(vscode, range) {
  const source = range || {};
  const p = (pos) => {
    const value = pos || {};
    return new vscode.Position(
      Math.max(0, Number(value.line) || 0),
      Math.max(0, Number(value.character) || 0)
    );
  };
  const start = p(source.start);
  const end = p(source.end);
  return new vscode.Range(start.line, start.character, end.line, end.character);
}

async function callLanguageProvider(reg, kind, vscode, document, position, range, msg, token) {
  const provider = reg.provider;
  switch (kind) {
    case 'inlineCompletion': {
      const rawContext = msg.context && typeof msg.context === 'object' ? msg.context : {};
      const triggerKind = typeof msg.triggerKind === 'number'
        ? msg.triggerKind
        : (typeof rawContext.triggerKind === 'number' ? rawContext.triggerKind : 0);
      let selectedCompletionInfo;
      const selected = rawContext.selectedCompletionInfo;
      if (selected && typeof selected === 'object' && selected.range) {
        const start = lspPosition(selected.range.start);
        const end = lspPosition(selected.range.end);
        selectedCompletionInfo = {
          range: new vscode.Range(start.line, start.character, end.line, end.character),
          text: selected.text === undefined || selected.text === null ? '' : String(selected.text),
        };
      }
      if (typeof provider.provideInlineCompletionItems !== 'function') return undefined;
      return provider.provideInlineCompletionItems(document, position, {
        triggerKind,
        selectedCompletionInfo,
      }, token);
    }
    case 'completion': {
      const provide =
        typeof provider.provideCompletionItem === 'function'
          ? provider.provideCompletionItem
          : provider.provideCompletionItems;
      if (typeof provide !== 'function') return undefined;
      return provide.call(provider, document, position, token, {
        triggerKind: typeof msg.triggerKind === 'number' ? msg.triggerKind : 0,
        triggerCharacter: msg.triggerCharacter,
      });
    }
    case 'hover':
      return provider.provideHover ? provider.provideHover(document, position, token) : undefined;
    case 'definition':
      return provider.provideDefinition ? provider.provideDefinition(document, position, token) : undefined;
    case 'references':
      return provider.provideReferences
        ? provider.provideReferences(document, position, { includeDeclaration: true }, token)
        : undefined;
    case 'documentSymbol':
      return provider.provideDocumentSymbols
        ? provider.provideDocumentSymbols(document, token)
        : undefined;
    case 'documentHighlight':
      return provider.provideDocumentHighlights
        ? provider.provideDocumentHighlights(document, position, token)
        : undefined;
    case 'signatureHelp': {
      const raw = msg.context && typeof msg.context === 'object' ? msg.context : {};
      const context = {
        triggerKind:
          typeof msg.triggerKind === 'number'
            ? msg.triggerKind
            : typeof raw.triggerKind === 'number'
              ? raw.triggerKind
              : 1,
        triggerCharacter:
          msg.triggerCharacter !== undefined ? msg.triggerCharacter : raw.triggerCharacter,
        isRetrigger: Boolean(raw.isRetrigger),
        activeSignatureHelp: raw.activeSignatureHelp,
      };
      return provider.provideSignatureHelp
        ? provider.provideSignatureHelp(document, position, token, context)
        : undefined;
    }
    case 'inlayHints':
      return provider.provideInlayHints
        ? provider.provideInlayHints(document, range, token)
        : undefined;
    case 'inlayHint': {
      if (!provider.provideInlayHints) return undefined;
      const lastLine = Math.max(0, document.lineCount - 1);
      const fullRange = new vscode.Range(0, 0, lastLine, document.lineAt(lastLine).text.length);
      return provider.provideInlayHints(document, fullRange, token);
    }
    case 'codeLens': {
      if (typeof provider.provideCodeLenses !== 'function') return [];
      const list = await provider.provideCodeLenses(document, token);
      if (!Array.isArray(list)) return [];
      if (typeof provider.resolveCodeLens !== 'function') return list;
      const out = [];
      for (let item of list) {
        if (item && typeof provider.resolveCodeLens === 'function' && (!item.command || item.command.command === undefined)) {
          try {
            const resolved = await provider.resolveCodeLens(item, token);
            if (resolved) item = resolved;
          } catch (err) {
            log(`code lens resolve failed: ${err && err.message ? err.message : err}`);
          }
        }
        out.push(item);
        if (out.length >= 5000) break;
      }
      return out;
    }
    case 'onTypeFormatting': {
      if (!provider.provideOnTypeFormattingEdits) return undefined;
      const ch =
        msg.triggerCharacter !== undefined && msg.triggerCharacter !== null
          ? String(msg.triggerCharacter)
          : String((msg.context && msg.context.ch) || '');
      const options =
        msg.context && typeof msg.context.options === 'object'
          ? msg.context.options
          : { tabSize: 4, insertSpaces: true };
      return provider.provideOnTypeFormattingEdits(document, position, ch, options, token);
    }
    case 'documentLink': {
      if (typeof provider.provideDocumentLinks !== 'function') return [];
      const raw = await provider.provideDocumentLinks(document, token);
      const list = Array.isArray(raw) ? raw : [];
      if (typeof provider.resolveDocumentLink !== 'function') return list;
      const resolved = [];
      for (const link of list) {
        if (!link || typeof link !== 'object' || link.target) {
          resolved.push(link);
          continue;
        }
        try {
          const next = await provider.resolveDocumentLink(link, token);
          resolved.push(next || link);
        } catch (err) {
          log(`documentLink resolve failed: ${err && err.stack ? err.stack : err}`);
          resolved.push(link);
        }
      }
      return resolved;
    }
    case 'selectionRange': {
      if (!provider.provideSelectionRanges) return undefined;
      const rawPositions =
        msg.context && Array.isArray(msg.context.positions) ? msg.context.positions : null;
      const positions =
        rawPositions && rawPositions.length > 0
          ? rawPositions.map(
              (p) =>
                new vscode.Position(
                  Math.max(0, Number(p && p.line) || 0),
                  Math.max(0, Number(p && p.character) || 0)
                )
            )
          : [position];
      return provider.provideSelectionRanges(document, positions, token);
    }
    case 'callHierarchy':
    case 'prepareCallHierarchy':
      return provider.prepareCallHierarchy
        ? provider.prepareCallHierarchy(document, position, token)
        : undefined;
    case 'foldingRange': {
      if (!provider.provideFoldingRanges) return undefined;
      const context =
        msg.context && typeof msg.context === 'object' && Object.keys(msg.context).length > 0
          ? msg.context
          : { rangeLimit: 5000 };
      return provider.provideFoldingRanges(document, context, token);
    }
    case 'workspaceSymbol': {
      if (!provider.provideWorkspaceSymbols) return undefined;
      const rawQuery =
        msg.context && msg.context.query !== undefined
          ? msg.context.query
          : msg.query !== undefined
            ? msg.query
            : '';
      return provider.provideWorkspaceSymbols(
        String(rawQuery === undefined || rawQuery === null ? '' : rawQuery),
        token
      );
    }
    case 'documentSemanticTokens':
      return provider.provideDocumentSemanticTokens
        ? provider.provideDocumentSemanticTokens(document, token)
        : undefined;
    case 'documentRangeSemanticTokens':
      return provider.provideDocumentRangeSemanticTokens
        ? provider.provideDocumentRangeSemanticTokens(document, range, token)
        : undefined;
    case 'semanticTokens': {
      const legend = reg.extra && reg.extra.legend ? reg.extra.legend : {};
      const useRange = Boolean(reg.extra && reg.extra.range) || reg.kind === 'documentRangeSemanticTokens';
      const lastLine = Math.max(0, document.lineCount - 1);
      const fullRange = new vscode.Range(0, 0, lastLine, document.lineAt(lastLine).text.length);
      let result;
      if (useRange) {
        if (typeof provider.provideDocumentRangeSemanticTokens !== 'function') return [];
        result = await provider.provideDocumentRangeSemanticTokens(document, fullRange, token);
      } else {
        if (typeof provider.provideDocumentSemanticTokens !== 'function') return [];
        result = await provider.provideDocumentSemanticTokens(document, token);
      }
      return decodeSemanticTokensResult(result, legend);
    }
    case 'documentColor':
      return provider.provideDocumentColors
        ? provider.provideDocumentColors(document, token)
        : undefined;
    case 'colorPresentation': {
      if (!provider.provideColorPresentations) return undefined;
      const raw = msg.context && typeof msg.context === 'object' ? msg.context : {};
      const c = raw.color || {};
      const color = new vscode.Color(
        Number(c.red) || 0,
        Number(c.green) || 0,
        Number(c.blue) || 0,
        Number(c.alpha) || 0
      );
      const context = {
        document,
        range: raw.range ? vscodeRangeFromLsp(vscode, raw.range) : range,
      };
      return provider.provideColorPresentations(color, context, token);
    }
    case 'linkedEditingRange':
      return provider.provideLinkedEditingRanges
        ? provider.provideLinkedEditingRanges(document, position, token)
        : undefined;
    case 'formatting': {
      if (!provider.provideDocumentFormattingEdits) return undefined;
      const options = msg.context && typeof msg.context.options === 'object'
        ? msg.context.options
        : { tabSize: 4, insertSpaces: true };
      return provider.provideDocumentFormattingEdits(document, options, token);
    }
    case 'rangeFormatting': {
      if (!provider.provideDocumentRangeFormattingEdits) return undefined;
      const options = msg.context && typeof msg.context.options === 'object'
        ? msg.context.options
        : { tabSize: 4, insertSpaces: true };
      return provider.provideDocumentRangeFormattingEdits(document, range, options, token);
    }
    case 'codeAction': {
      if (!provider.provideCodeActions) return undefined;
      const context = {
        diagnostics: Array.isArray(msg.context && msg.context.diagnostics) ? msg.context.diagnostics : [],
        triggerKind: msg.context && msg.context.triggerKind ? msg.context.triggerKind : 1,
        only: msg.context && msg.context.only,
      };
      return provider.provideCodeActions(document, range, context, token);
    }
    case 'rename':
      return provider.provideRenameEdits
        ? provider.provideRenameEdits(document, position, String(msg.newName || ''), token)
        : undefined;
    default:
      return undefined;
  }
}

function withProviderTimeout(promise, source) {
  return new Promise((resolve, reject) => {
    let settled = false;
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      try {
        if (source && typeof source.cancel === 'function') source.cancel();
      } catch (_err) {
        // ignore
      }
      resolve(undefined);
    }, LANGUAGE_PROVIDER_TIMEOUT_MS);
    if (timer && typeof timer.unref === 'function') timer.unref();
    Promise.resolve(promise).then(
      (value) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(value);
      },
      (err) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        reject(err);
      }
    );
  });
}

async function ensureLanguageActivated(languageId) {
  const candidates = eligibleExtensionsForEvents([`onLanguage:${languageId}`]);
  for (const ext of candidates) {
    await activateExtension(ext);
  }
}

async function handleLanguageRequest(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : 0;
  const kind = String(msg.kind === undefined || msg.kind === null ? '' : msg.kind);
  const languageId = String(msg.languageId === undefined || msg.languageId === null ? 'plaintext' : msg.languageId);
  const sendResponse = (payload) => send({ type: 'languageResponse', requestId, kind, ...payload });
  try {
    await ensureLanguageActivated(languageId);
    const path = String(msg.path === undefined || msg.path === null ? '' : msg.path);
    let document;
    if (!path && kind === 'workspaceSymbol') {
      document = undefined;
    } else {
      document = await vscode.workspace.openTextDocument(path);
      if (document && languageId && document.languageId !== languageId) {
        document.languageId = languageId;
      }
    }
    let providerKinds;
    if (kind === 'prepareCallHierarchy') providerKinds = new Set(['callHierarchy']);
    else if (kind === 'colorPresentation') providerKinds = new Set(['documentColor']);
    else if (kind === 'semanticTokens') {
      providerKinds = new Set(['semanticTokens', 'documentSemanticTokens', 'documentRangeSemanticTokens']);
    } else if (kind === 'inlayHint') {
      providerKinds = new Set(['inlayHint', 'inlayHints']);
    } else {
      providerKinds = new Set([kind]);
    }
    const providers = [];
    for (const reg of state.languageProviders.values()) {
      if (!providerKinds.has(reg.kind)) continue;
      let score = 0;
      try {
        if (document) {
          score = vscode.languages.match(reg.selector, document);
        } else if (
          reg.selector === '*' ||
          (Array.isArray(reg.selector) && reg.selector.includes('*')) ||
          (reg.selector &&
            typeof reg.selector === 'object' &&
            reg.selector.language === '*' &&
            reg.selector.scheme === undefined)
        ) {
          score = 10;
        }
      } catch (_err) {
        score = 0;
      }
      if (score > 0) providers.push(reg);
    }
    if (providers.length === 0) {
      sendResponse({ matched: false, ok: true, result: null });
      return;
    }
    const position = new vscode.Position(Math.max(0, Number(msg.line) || 0), Math.max(0, Number(msg.character) || 0));
    const endLine = typeof msg.endLine === 'number' ? msg.endLine : position.line;
    const endCharacter = typeof msg.endCharacter === 'number' ? msg.endCharacter : position.character;
    const range = new vscode.Range(position.line, position.character, endLine, endCharacter);
    const results = [];
    const errors = [];
    for (const reg of providers) {
      const source = new vscode.CancellationTokenSource();
      try {
        const value = await withProviderTimeout(
          callLanguageProvider(reg, kind, vscode, document, position, range, msg, source.token),
          source
        );
        results.push(value);
      } catch (err) {
        errors.push(err && err.message ? err.message : String(err));
        log(`language provider (${kind}) failed: ${err && err.stack ? err.stack : err}`);
      } finally {
        try {
          source.dispose();
        } catch (_err) {
          // ignore
        }
      }
    }
    if (errors.length > 0 && errors.length === providers.length) {
      sendResponse({ matched: true, ok: false, error: errors[0] });
      return;
    }
    const normalized = normalizeLanguageResult(kind, results);
    if (
      normalized &&
      typeof normalized === 'object' &&
      (kind === 'documentSemanticTokens' || kind === 'documentRangeSemanticTokens')
    ) {
      for (const reg of providers) {
        if (reg.extra && reg.extra.legend) {
          normalized.legend = reg.extra.legend;
          break;
        }
      }
    }
    sendResponse({ matched: true, ok: true, result: normalized });
  } catch (err) {
    sendResponse({
      matched: false,
      ok: false,
      error: err && err.message ? err.message : String(err),
    });
  }
}

// ---------------------------------------------------------------------------
// Bridge installed before the shim/extension code runs
// ---------------------------------------------------------------------------

function contributedLanguageIdForPath(pathValue) {
  const full = String(pathValue === undefined || pathValue === null ? '' : pathValue);
  if (!full) return undefined;
  const base = nodePath.basename(full);
  const lowerBase = base.toLowerCase();
  const ext = nodePath.extname(full).slice(1).toLowerCase();
  let filenameMatch;
  let extensionMatch;
  let patternMatch;
  for (const extension of state.extensions) {
    if (!extension.enabled) continue;
    const languages = Array.isArray(extension.languages) ? extension.languages : [];
    for (const language of languages) {
      if (!language || typeof language.id !== 'string' || !language.id) continue;
      for (const filename of language.filenames || []) {
        if (String(filename).toLowerCase() === lowerBase) filenameMatch = language.id;
      }
      if (ext) {
        for (const raw of language.extensions || []) {
          const normalized = String(raw).trim().replace(/^\./, '').toLowerCase();
          if (normalized && normalized === ext) extensionMatch = language.id;
        }
      }
      for (const pattern of language.filenamePatterns || []) {
        try {
          const re = globToRegExp(pattern);
          if (re.test(base) || re.test(full)) patternMatch = language.id;
        } catch (_err) {
          // Ignore malformed patterns.
        }
      }
    }
  }
  return filenameMatch || extensionMatch || patternMatch;
}

function contributedLanguageIds() {
  const ids = [];
  for (const extension of state.extensions) {
    if (!extension.enabled) continue;
    for (const language of extension.languages || []) {
      if (language && typeof language.id === 'string' && language.id && !ids.includes(language.id)) {
        ids.push(language.id);
      }
    }
  }
  return ids;
}

const bridge = {
  send,
  log,
  nextId() {
    return state.nextId++;
  },
  getSettings() {
    return state.settings;
  },
  isWorkbench() {
    return state.workbench === true;
  },
  getSettingDefaults() {
    return state.configDefaults;
  },
  getSettingDefault(key) {
    const k = String(key);
    return Object.prototype.hasOwnProperty.call(state.configDefaults, k)
      ? { found: true, value: state.configDefaults[k] }
      : { found: false };
  },
  getSettingSchema(key) {
    const k = String(key);
    return Object.prototype.hasOwnProperty.call(state.configMeta, k) ? state.configMeta[k] : null;
  },
  getLanguageSettingDefaults(languageId) {
    const lang = String(languageId);
    return Object.prototype.hasOwnProperty.call(state.languageConfigDefaults, lang)
      ? state.languageConfigDefaults[lang]
      : {};
  },
  getLanguageSettingDefault(languageId, key) {
    const lang = String(languageId);
    const k = String(key);
    const defaults = state.languageConfigDefaults[lang];
    if (!defaults || !Object.prototype.hasOwnProperty.call(defaults, k)) return { found: false };
    const meta = state.configMeta[k];
    if (meta && typeof meta.scope === 'string' && meta.scope !== 'language-overridable') {
      return { found: false };
    }
    return { found: true, value: defaults[k] };
  },
  getWorkspaceRoot() {
    return state.workspaceRoot;
  },
  languageIdForPath(pathValue) {
    return contributedLanguageIdForPath(pathValue);
  },
  getEnvInfo() {
    const rawLang = process.env.LC_ALL || process.env.LC_MESSAGES || process.env.LANG || 'en';
    let language = String(rawLang).split('.')[0].replace('_', '-') || 'en';
    if (language === 'C' || language === 'POSIX') language = 'en';
    return {
      appRoot: HOST_DIR,
      language,
      uriScheme: 'bucode',
      machineId: state.machineId,
      sessionId: state.sessionId,
      shell: process.env.SHELL || '/bin/bash',
      uiKind: 1,
      logLevel: state.envLogLevel,
      isTelemetryEnabled: false,
      themeKind: state.themeKind,
    };
  },
  openExternal(uri) {
    const requestId = state.nextId++;
    return requestWithAck(
      requestId,
      { type: 'openExternal', requestId, uri: String(uri === undefined || uri === null ? '' : uri) },
      { ok: false }
    ).then((msg) => msg.ok === true);
  },
  getContributedLanguageIds() {
    return contributedLanguageIds();
  },
  setContext(key, value) {
    const name = String(key === undefined || key === null ? '' : key);
    if (!name) return false;
    state.contextKeys[name] = value;
    send({ type: 'contextKey', key: name, value });
    return true;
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
  async activateTaskProviders(type) {
    const wanted = typeof type === 'string' && type ? type : null;
    const event = wanted ? `onTaskType:${wanted}` : null;
    const candidates = state.extensions.filter(
      (ext) =>
        !ext.disabled &&
        !ext.activated &&
        !ext.failed &&
        ext.activationEvents.some((ev) =>
          event ? ev === event : typeof ev === 'string' && ev.startsWith('onTaskType:')
        )
    );
    for (const ext of candidates) {
      await activateExtension(ext);
    }
  },
  requestMessage(level, text, items) {
    const requestId = state.nextId++;
    if (!Array.isArray(items) || items.length === 0) {
      send({ type: 'message', level: String(level), text: String(text) });
      return Promise.resolve(undefined);
    }
    return new Promise((resolve) => {
      state.pendingUi.set(requestId, resolve);
      send({
        type: 'notification',
        requestId,
        level: String(level),
        text: String(text),
        items: items.map((item) => String(item)),
      });
    });
  },
  requestQuickPick(payload) {
    const requestId = state.nextId++;
    return new Promise((resolve) => {
      state.pendingUi.set(requestId, resolve);
      send({ ...payload, type: 'showQuickPick', requestId });
    });
  },
  requestInputBox(payload) {
    const requestId = state.nextId++;
    return new Promise((resolve) => {
      state.pendingUi.set(requestId, resolve);
      send({ ...payload, type: 'showInputBox', requestId });
    });
  },
  requestTask(executionId, task) {
    const requestId = state.nextId++;
    send({ type: 'executeTask', requestId, executionId: String(executionId), task });
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        if (state.pendingTasks.delete(requestId)) {
          resolve({ ok: false, error: 'task start timed out' });
        }
      }, 5000);
      if (timer && typeof timer.unref === 'function') timer.unref();
      state.pendingTasks.set(requestId, (result) => {
        clearTimeout(timer);
        state.pendingTasks.delete(requestId);
        resolve(result);
      });
    });
  },
  resolveProblemMatchers(names, cwd) {
    if (!Array.isArray(names)) return [];
    const out = [];
    for (const rawName of names) {
      if (typeof rawName !== 'string' || !rawName.trim()) continue;
      const key = rawName.replace(/^\$/, '').trim();
      const raw = state.problemMatchers.get(key);
      if (!raw) continue;
      const normalized = normalizeTaskProblemMatcher(raw, cwd);
      if (normalized) out.push(normalized);
    }
    return out;
  },
  taskOutput(executionId, text) {
    send({ type: 'taskOutput', executionId: String(executionId), text: String(text) });
  },
  taskClose(executionId, exitCode) {
    send({
      type: 'taskClose',
      executionId: String(executionId),
      exitCode: typeof exitCode === 'number' ? exitCode : undefined,
    });
  },
  taskTerminate(executionId) {
    send({ type: 'taskTerminate', executionId: String(executionId) });
  },
  debugConsoleAppend(sessionId, text, newline) {
    send({
      type: 'debugConsoleAppend',
      sessionId: sessionId === undefined || sessionId === null ? undefined : String(sessionId),
      text: String(text === undefined || text === null ? '' : text),
      newline: Boolean(newline),
    });
  },
  createTerminal(payload) {
    send({ ...payload, type: 'createTerminal' });
  },
  updateSetting(key, value, target) {
    const settingKey = String(key);
    const isRemove = value === undefined || value === null;
    let previousSettings;
    try {
      previousSettings = JSON.parse(JSON.stringify(state.settings));
    } catch (_err) {
      previousSettings = { ...state.settings };
    }
    deleteSettingKey(state.settings, settingKey);
    if (!isRemove) state.settings[settingKey] = value;
    const requestId = state.nextId++;
    return new Promise((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        state.pendingSettingUpdates.delete(requestId);
        resolve();
      }, 800);
      if (timer && typeof timer.unref === 'function') timer.unref();
      state.pendingSettingUpdates.set(requestId, {
        timer,
        previousSettings,
        resolve(msg) {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          if (msg && msg.ok === false) {
            state.settings = previousSettings;
            bridge.dispatch.configurationChanged();
            reject(new Error(msg.error || 'setting update failed'));
            return;
          }
          resolve();
        },
      });
      send({
        type: 'settingUpdate',
        requestId,
        key: settingKey,
        value: isRemove ? null : value,
        target,
      });
    });
  },
  uiRequest(kind, payload) {
    return new Promise((resolve) => {
      const requestId = state.nextId++;
      state.pendingUi.set(requestId, { resolve });
      const extra = payload && typeof payload === 'object' && !Array.isArray(payload) ? payload : {};
      send({ ...extra, type: 'uiRequest', requestId, kind: String(kind) });
    });
  },
  showDocument(pathValue, options) {
    if (pathValue === undefined || pathValue === null || pathValue === '') {
      return Promise.resolve(false);
    }
    const requestId = state.nextId++;
    const opts = options && typeof options === 'object' ? options : {};
    const event = { type: 'showDocument', requestId, path: String(pathValue) };
    const selection = normalizeSelection(opts.selection);
    if (selection) event.selection = selection;
    if (opts.preserveFocus) event.preserveFocus = true;
    if (opts.preview !== undefined) event.preview = Boolean(opts.preview);
    return requestWithAck(requestId, event, { ok: true }).then((msg) => msg.ok !== false);
  },
  saveDocument(pathValue) {
    if (pathValue === undefined || pathValue === null || pathValue === '') {
      return Promise.resolve(false);
    }
    const requestId = state.nextId++;
    return requestWithAck(
      requestId,
      { type: 'saveDocument', requestId, path: String(pathValue) },
      { ok: false }
    ).then((msg) => msg.ok === true);
  },
  saveAll(paths) {
    const requestId = state.nextId++;
    const list = Array.isArray(paths) ? paths.filter((p) => typeof p === 'string' && p) : [];
    return requestWithAck(
      requestId,
      { type: 'saveAll', requestId, paths: list },
      { ok: false }
    ).then((msg) => msg.ok === true);
  },
  applyWorkspaceEdit(edit) {
    const requestId = state.nextId++;
    const source = edit && typeof edit === 'object' ? edit : {};
    return requestWithAck(
      requestId,
      {
        type: 'applyWorkspaceEdit',
        requestId,
        edits: Array.isArray(source.edits) ? source.edits : [],
        fileOperations: Array.isArray(source.fileOperations) ? source.fileOperations : [],
      },
      { ok: false }
    ).then((msg) => msg.ok === true);
  },
  clipboardRead() {
    const requestId = state.nextId++;
    return requestWithAck(
      requestId,
      { type: 'clipboardRead', requestId },
      { ok: true, value: '' }
    ).then((msg) => (typeof msg.value === 'string' ? msg.value : ''));
  },
  clipboardWrite(text) {
    const requestId = state.nextId++;
    return requestWithAck(
      requestId,
      { type: 'clipboardWrite', requestId, text: String(text === undefined || text === null ? '' : text) },
      { ok: true }
    ).then((msg) => msg.ok !== false);
  },
  terminalCreate(id, options) {
    const opts = options && typeof options === 'object' ? options : {};
    const msg = {
      type: 'terminalCreate',
      id: Number(id) || 0,
      name: typeof opts.name === 'string' ? opts.name : 'terminal',
    };
    if (typeof opts.cwd === 'string' && opts.cwd) msg.cwd = opts.cwd;
    if (opts.shellPath) msg.shellPath = String(opts.shellPath);
    if (Array.isArray(opts.shellArgs)) msg.shellArgs = opts.shellArgs.map(String);
    if (opts.env && typeof opts.env === 'object') msg.env = opts.env;
    if (opts.pty === true) msg.pty = true;
    send(msg);
  },
  terminalPtyWrite(id, data) {
    send({
      type: 'terminalPtyWrite',
      id: Number(id) || 0,
      data: String(data === undefined || data === null ? '' : data),
    });
  },
  terminalPtyExit(id, code) {
    const msg = { type: 'terminalPtyExit', id: Number(id) || 0 };
    if (typeof code === 'number' && Number.isFinite(code)) msg.code = code;
    send(msg);
  },
  terminalSendText(id, text, addNewline) {
    send({
      type: 'terminalSendText',
      id: Number(id) || 0,
      text: String(text === undefined || text === null ? '' : text),
      addNewline: addNewline !== false,
    });
  },
  terminalShow(id, preserveFocus) {
    send({ type: 'terminalShow', id: Number(id) || 0, preserveFocus: Boolean(preserveFocus) });
  },
  terminalHide(id) {
    send({ type: 'terminalHide', id: Number(id) || 0 });
  },
  terminalDispose(id) {
    send({ type: 'terminalDispose', id: Number(id) || 0 });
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
  requestSnippet(requestId, pathValue, snippet) {
    send({
      type: 'applySnippet',
      requestId,
      path: String(pathValue),
      snippet: String(snippet),
    });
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
  startDebugging(requestId, target, folder) {
    return debugRequest(requestId, 'startDebugging', () => {
      const msg = { type: 'startDebugging', requestId };
      if (typeof target === 'string') msg.name = target;
      else if (target && typeof target === 'object') msg.configuration = target;
      if (folder !== undefined && folder !== null && folder !== '') msg.folder = String(folder);
      send(msg);
    });
  },
  stopDebugging(requestId, sessionId) {
    return debugRequest(requestId, 'stopDebugging', () => {
      const msg = { type: 'stopDebugging', requestId };
      if (sessionId !== undefined && sessionId !== null && sessionId !== '') {
        msg.sessionId = String(sessionId);
      }
      send(msg);
    });
  },
  addBreakpoints(requestId, breakpoints) {
    return debugRequest(requestId, 'addBreakpoints', () => {
      send({
        type: 'addBreakpoints',
        requestId,
        breakpoints: Array.isArray(breakpoints) ? breakpoints : [],
      });
    });
  },
  removeBreakpoints(requestId, breakpoints) {
    return debugRequest(requestId, 'removeBreakpoints', () => {
      send({
        type: 'removeBreakpoints',
        requestId,
        breakpoints: Array.isArray(breakpoints) ? breakpoints : [],
      });
    });
  },
  registerFileSystemWatcher(
    globPattern,
    ignoreCreateEvents,
    ignoreChangeEvents,
    ignoreDeleteEvents
  ) {
    const id = state.nextFileSystemWatcherId++;
    const spec = watcherGlobSpec(globPattern);
    state.fileSystemWatchers.set(id, {
      id,
      basePath: spec.basePath,
      pattern: spec.pattern,
      regex: null,
      ignoreCreate: Boolean(ignoreCreateEvents),
      ignoreChange: Boolean(ignoreChangeEvents),
      ignoreDelete: Boolean(ignoreDeleteEvents),
    });
    return id;
  },
  unregisterFileSystemWatcher(id) {
    state.fileSystemWatchers.delete(Number(id));
  },
  registerTreeDataProvider(viewId, provider, token) {
    registerTreeProvider(String(viewId), provider, token);
    return true;
  },
  unregisterTreeDataProvider(viewId, token) {
    unregisterTreeProvider(String(viewId), token);
  },
  createWebviewPanel(viewType, title, showOptions) {
    const panelId = `webview-${state.nextWebviewId++}`;
    send({
      type: 'webviewCreated',
      panelId,
      viewType: String(viewType === undefined || viewType === null ? '' : viewType),
      title: String(title === undefined || title === null ? '' : title),
    });
    return panelId;
  },
  registerWebviewPanel(panelId, controller) {
    state.webviews.set(String(panelId), controller || {});
  },
  registerWebviewPanelSerializer(viewType, token) {
    state.webviewPanelSerializers.set(String(viewType), token);
  },
  unregisterWebviewPanelSerializer(viewType, token) {
    const id = String(viewType);
    if (state.webviewPanelSerializers.get(id) === token) {
      state.webviewPanelSerializers.delete(id);
    }
  },
  registerCustomEditorProvider(viewType, token) {
    state.customEditorProviders.set(String(viewType), token);
  },
  unregisterCustomEditorProvider(viewType, token) {
    const id = String(viewType);
    if (state.customEditorProviders.get(id) === token) {
      state.customEditorProviders.delete(id);
    }
  },
  registerTerminalProfileProvider(id, token) {
    state.terminalProfileProviders.set(String(id), token);
  },
  unregisterTerminalProfileProvider(id, token) {
    const key = String(id);
    if (state.terminalProfileProviders.get(key) === token) {
      state.terminalProfileProviders.delete(key);
    }
  },
  updateWebview(panelId, html) {
    send({
      type: 'webviewUpdate',
      panelId: String(panelId),
      html: html === undefined || html === null ? '' : String(html),
    });
  },
  postWebviewMessage(panelId, message) {
    send({ type: 'webviewPostMessage', panelId: String(panelId), message });
    return true;
  },
  revealWebview(panelId) {
    send({ type: 'webviewReveal', panelId: String(panelId) });
  },
  disposeWebview(panelId) {
    disposeWebviewInternal(String(panelId), true);
  },
  registerWebviewViewProvider(viewId, provider, token, options) {
    const id = String(viewId);
    const existing = state.webviewViewProviders.get(id);
    if (existing && existing.token && token && existing.token !== token) return;
    state.webviewViewProviders.set(id, {
      provider,
      token,
      options: options && typeof options === 'object' ? options : {},
    });
  },
  unregisterWebviewViewProvider(viewId, token) {
    const id = String(viewId);
    const existing = state.webviewViewProviders.get(id);
    if (!existing) return;
    if (token && existing.token && existing.token !== token) return;
    state.webviewViewProviders.delete(id);
    const viewEntry = state.webviewViews.get(id);
    if (viewEntry) {
      state.webviewViews.delete(id);
      try {
        if (viewEntry.tokenSource && typeof viewEntry.tokenSource.dispose === 'function') {
          viewEntry.tokenSource.dispose();
        }
      } catch (_err) {
        // ignore
      }
    }
  },
  updateWebviewView(viewId, html) {
    send({
      type: 'webviewViewUpdate',
      viewId: String(viewId),
      html: html === undefined || html === null ? '' : String(html),
    });
  },
  postWebviewViewMessage(viewId, message) {
    send({ type: 'webviewViewPostMessage', viewId: String(viewId), message });
    return true;
  },
  showWebviewView(viewId) {
    send({ type: 'webviewViewShow', viewId: String(viewId) });
  },
  registerLanguageProvider(kind, selector, provider, token, extra) {
    const id = state.nextLanguageProviderId++;
    state.languageProviders.set(id, {
      id,
      kind: String(kind),
      selector,
      provider,
      token,
      extra: extra && typeof extra === 'object' ? extra : {},
    });
    return id;
  },
  unregisterLanguageProvider(id, token) {
    const key = typeof id === 'number' ? id : Number(id);
    const existing = state.languageProviders.get(key);
    if (!existing) return;
    if (token && existing.token && existing.token !== token) return;
    state.languageProviders.delete(key);
  },
  setLanguageConfiguration(languageId, configuration, token) {
    const key = String(languageId === undefined || languageId === null ? '' : languageId).trim();
    if (!key) return;
    const effective =
      configuration && typeof configuration === 'object' ? configuration : {};
    let stack = state.languageConfigurations.get(key);
    if (!stack) {
      stack = [];
      state.languageConfigurations.set(key, stack);
    }
    if (token !== undefined && token !== null) {
      const existing = stack.findIndex((entry) => entry.token === token);
      if (existing >= 0) stack.splice(existing, 1);
    }
    stack.push({ token, configuration: effective });
    send({ type: 'languageConfiguration', languageId: key, configuration: effective });
  },
  unregisterLanguageConfiguration(languageId, token) {
    const key = String(languageId === undefined || languageId === null ? '' : languageId).trim();
    if (!key) return;
    const stack = state.languageConfigurations.get(key);
    if (!stack || stack.length === 0) return;
    const index =
      token !== undefined && token !== null
        ? stack.findIndex((entry) => entry.token === token)
        : stack.length - 1;
    if (index < 0) return;
    stack.splice(index, 1);
    if (stack.length === 0) {
      state.languageConfigurations.delete(key);
    }
    const effective = stack.length > 0 ? stack[stack.length - 1].configuration : null;
    send({ type: 'languageConfiguration', languageId: key, configuration: effective });
  },
  registerChatParticipant(id, participant, token) {
    const key = String(id === undefined || id === null ? '' : id);
    if (!key) return;
    state.chatParticipants.set(key, { id: key, participant, token });
  },
  unregisterChatParticipant(id, token) {
    const key = String(id === undefined || id === null ? '' : id);
    const existing = state.chatParticipants.get(key);
    if (!existing) return;
    if (token && existing.token && existing.token !== token) return;
    state.chatParticipants.delete(key);
  },
  registerUriHandler(token) {
    state.uriHandlerTokens.add(token);
  },
  unregisterUriHandler(token) {
    state.uriHandlerTokens.delete(token);
  },
  dispatch: {
    activeEditorChanged() {},
    configurationChanged() {},
    documentOpened() {},
    documentChanged() {},
    documentSaved() {},
    documentClosed() {},
    selectionChanged() {},
    fileSystemWatcherEvent(watcherId, kind, pathValue) {
      if (vscode && typeof vscode.__fireFileSystemWatcherEvent === 'function') {
        vscode.__fireFileSystemWatcherEvent(watcherId, kind, pathValue);
      }
    },
    webviewViewMessage() {},
    handleUri() {
      return false;
    },
    restoreWebviewPanel() {
      return false;
    },
    openCustomEditor() {
      return false;
    },
    launchTerminalProfile() {
      return false;
    },
    terminalPtyOpen() {},
    terminalPtyInput() {},
    terminalPtyResize() {},
    terminalPtyClose() {},
    progressCancel() {},
    themeChanged() {},
    logLevelChanged() {},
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
          const localizeConfigurationPart = (part) => {
            if (!part || typeof part !== 'object') return;
            if (typeof part.title === 'string') part.title = localize(part.title);
            if (!part.properties || typeof part.properties !== 'object') return;
            for (const schema of Object.values(part.properties)) {
              if (!schema || typeof schema !== 'object') continue;
              for (const field of ['description', 'markdownDescription', 'deprecationMessage']) {
                if (typeof schema[field] === 'string') schema[field] = localize(schema[field]);
              }
              for (const field of ['enumDescriptions', 'markdownEnumDescriptions']) {
                if (Array.isArray(schema[field])) {
                  schema[field] = schema[field].map((entry) => localize(entry));
                }
              }
            }
          };
          const rawConfiguration = manifest.contributes.configuration;
          if (Array.isArray(rawConfiguration)) {
            for (const part of rawConfiguration) localizeConfigurationPart(part);
          } else {
            localizeConfigurationPart(rawConfiguration);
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

function deleteSettingKey(settings, key) {
  if (!settings || typeof settings !== 'object') return;
  if (Object.prototype.hasOwnProperty.call(settings, key)) delete settings[key];
  const parts = String(key).split('.');
  if (parts.length < 2) return;
  let current = settings;
  for (let i = 0; i < parts.length - 1; i++) {
    if (!current || typeof current !== 'object') return;
    current = current[parts[i]];
  }
  if (current && typeof current === 'object' && Object.prototype.hasOwnProperty.call(current, parts[parts.length - 1])) {
    delete current[parts[parts.length - 1]];
  }
}

function cloneJsonValue(value) {
  if (value === undefined) return undefined;
  try {
    return JSON.parse(JSON.stringify(value));
  } catch (_err) {
    return value;
  }
}

function recordConfigurationContributions(manifest, extensionId) {
  if (!manifest || !manifest.contributes || typeof manifest.contributes !== 'object') return;
  const rawConfig = manifest.contributes.configuration;
  const parts = Array.isArray(rawConfig)
    ? rawConfig
    : rawConfig && typeof rawConfig === 'object'
      ? [rawConfig]
      : [];
  for (const part of parts) {
    if (!part || typeof part !== 'object') continue;
    const properties = part.properties;
    if (!properties || typeof properties !== 'object' || Array.isArray(properties)) continue;
    for (const [key, schema] of Object.entries(properties)) {
      if (!key || !schema || typeof schema !== 'object' || Array.isArray(schema)) continue;
      if (!Object.prototype.hasOwnProperty.call(state.configMeta, key)) {
        state.configMeta[key] = { ...schema, id: key, extension: extensionId };
      }
      if (
        Object.prototype.hasOwnProperty.call(schema, 'default') &&
        !Object.prototype.hasOwnProperty.call(state.configDefaults, key)
      ) {
        state.configDefaults[key] = cloneJsonValue(schema.default);
      }
    }
  }
  const rawDefaults = manifest.contributes.configurationDefaults;
  if (rawDefaults && typeof rawDefaults === 'object' && !Array.isArray(rawDefaults)) {
    for (const [languageId, defaults] of Object.entries(rawDefaults)) {
      if (!languageId || !defaults || typeof defaults !== 'object' || Array.isArray(defaults)) continue;
      for (const [key, value] of Object.entries(defaults)) {
        if (!key) continue;
        const meta = state.configMeta[key];
        if (meta && typeof meta.scope === 'string' && meta.scope !== 'language-overridable') continue;
        if (!state.languageConfigDefaults[languageId]) state.languageConfigDefaults[languageId] = {};
        if (!Object.prototype.hasOwnProperty.call(state.languageConfigDefaults[languageId], key)) {
          state.languageConfigDefaults[languageId][key] = cloneJsonValue(value);
        }
      }
    }
  }
}

function discoverExtensions() {
  const seenDirs = new Set();
  const seenIds = new Set();
  const matcherRegistry = new Map();
  const patternRegistry = new Map();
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
      if (enabled) recordConfigurationContributions(manifest, id);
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
      const addActivationEvent = (event) => {
        if (event && !activationEvents.includes(event)) activationEvents.push(event);
      };
      // Implicit activation events generated from contributions (VS Code
      // 1.74+): commands, declared languages, and views activate their
      // extension when used even without explicit activationEvents entries.
      if (enabled) {
        for (const command of contributedCommands) addActivationEvent(`onCommand:${command}`);
        if (manifest.contributes && typeof manifest.contributes === 'object') {
          if (Array.isArray(manifest.contributes.languages)) {
            for (const item of manifest.contributes.languages) {
              if (item && typeof item.id === 'string' && item.id.trim()) {
                addActivationEvent(`onLanguage:${item.id.trim()}`);
              }
            }
          }
          const rawViewsForActivation =
            manifest.contributes.views &&
            typeof manifest.contributes.views === 'object' &&
            !Array.isArray(manifest.contributes.views)
              ? manifest.contributes.views
              : {};
          for (const list of Object.values(rawViewsForActivation)) {
            if (!Array.isArray(list)) continue;
            for (const item of list) {
              if (item && typeof item.id === 'string' && item.id.trim()) {
                addActivationEvent(`onView:${item.id.trim()}`);
              }
            }
          }
          if (Array.isArray(manifest.contributes.customEditors)) {
            for (const item of manifest.contributes.customEditors) {
              if (item && typeof item.viewType === 'string' && item.viewType.trim()) {
                addActivationEvent(`onCustomEditor:${item.viewType.trim()}`);
              }
            }
          }
        }
      }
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
      const viewContainers = [];
      const views = [];
      if (enabled && manifest.contributes && typeof manifest.contributes === 'object') {
        const rawContainers =
          manifest.contributes.viewsContainers &&
          Array.isArray(manifest.contributes.viewsContainers.activitybar)
            ? manifest.contributes.viewsContainers.activitybar
            : [];
        for (const item of rawContainers) {
          if (!item || typeof item.id !== 'string' || !item.id.trim()) continue;
          const container = {
            id: item.id.trim(),
            title:
              typeof item.title === 'string' && item.title.trim() ? item.title.trim() : item.id.trim(),
            extension: id,
          };
          if (typeof item.icon === 'string' && item.icon.trim()) {
            container.icon = nodePath.resolve(extensionDir, item.icon);
          }
          if (typeof item.when === 'string' && item.when.trim()) {
            container.when = item.when.trim();
          }
          viewContainers.push(container);
        }
        const rawViews =
          manifest.contributes.views &&
          typeof manifest.contributes.views === 'object' &&
          !Array.isArray(manifest.contributes.views)
            ? manifest.contributes.views
            : {};
        for (const [container, list] of Object.entries(rawViews)) {
          if (!Array.isArray(list)) continue;
          for (const item of list) {
            if (!item || typeof item.id !== 'string' || !item.id.trim()) continue;
            const view = {
              id: item.id.trim(),
              name:
                typeof item.name === 'string' && item.name.trim() ? item.name.trim() : item.id.trim(),
              container: String(container),
              type: typeof item.type === 'string' && item.type ? item.type : 'tree',
              extension: id,
            };
            if (typeof item.icon === 'string' && item.icon.trim()) {
              view.icon = nodePath.resolve(extensionDir, item.icon);
            }
            if (typeof item.when === 'string' && item.when.trim()) {
              view.when = item.when.trim();
            }
            views.push(view);
          }
        }
      }
      const keybindings = [];
      if (enabled && manifest.contributes && typeof manifest.contributes === 'object') {
        const rawKeybindings = Array.isArray(manifest.contributes.keybindings)
          ? manifest.contributes.keybindings
          : [];
        for (const item of rawKeybindings) {
          if (!item || typeof item !== 'object') continue;
          if (typeof item.command !== 'string' || !item.command.trim()) continue;
          const binding = { command: item.command.trim(), extension: id };
          for (const field of ['key', 'when', 'mac', 'linux', 'win']) {
            if (typeof item[field] === 'string' && item[field].trim()) {
              binding[field] = item[field].trim();
            }
          }
          if (!binding.key && !binding.mac && !binding.linux && !binding.win) continue;
          keybindings.push(binding);
        }
      }
      const languages = [];
      const grammars = [];
      if (enabled && manifest.contributes && typeof manifest.contributes === 'object') {
        const rawLanguages = Array.isArray(manifest.contributes.languages)
          ? manifest.contributes.languages
          : [];
        for (const item of rawLanguages) {
          if (!item || typeof item !== 'object') continue;
          if (typeof item.id !== 'string' || !item.id.trim()) continue;
          const language = { id: item.id.trim(), extension: id };
          if (Array.isArray(item.aliases)) {
            const aliases = item.aliases
              .filter((a) => typeof a === 'string' && a.trim())
              .map((a) => a.trim());
            if (aliases.length) language.aliases = aliases;
          }
          for (const field of ['extensions', 'filenames', 'filenamePatterns']) {
            if (!Array.isArray(item[field])) continue;
            const values = item[field]
              .filter((v) => typeof v === 'string' && v.trim())
              .map((v) => v.trim());
            if (values.length) language[field] = values;
          }
          if (typeof item.configuration === 'string' && item.configuration.trim()) {
            language.configuration = nodePath.resolve(extensionDir, item.configuration.trim());
          }
          languages.push(language);
        }
        const rawGrammars = Array.isArray(manifest.contributes.grammars)
          ? manifest.contributes.grammars
          : [];
        for (const item of rawGrammars) {
          if (!item || typeof item !== 'object') continue;
          if (typeof item.path !== 'string' || !item.path.trim()) continue;
          if (typeof item.scopeName !== 'string' || !item.scopeName.trim()) continue;
          const grammar = {
            scopeName: item.scopeName.trim(),
            path: nodePath.resolve(extensionDir, item.path.trim()),
            extension: id,
          };
          if (typeof item.language === 'string' && item.language.trim()) {
            grammar.language = item.language.trim();
          }
          grammars.push(grammar);
        }
      }
      const chatParticipants = [];
      if (enabled && manifest.contributes && typeof manifest.contributes === 'object') {
        const rawParticipants = Array.isArray(manifest.contributes.chatParticipants)
          ? manifest.contributes.chatParticipants
          : [];
        for (const item of rawParticipants) {
          if (!item || typeof item !== 'object') continue;
          const pid = typeof item.id === 'string' ? item.id.trim() : '';
          if (!pid) continue;
          const name =
            typeof item.name === 'string' && item.name.trim() ? item.name.trim() : pid;
          const participant = {
            id: pid,
            name,
            fullName:
              typeof item.fullName === 'string' && item.fullName.trim()
                ? item.fullName.trim()
                : name,
            description: typeof item.description === 'string' ? item.description : '',
            isSticky: Boolean(item.isSticky),
            extension: id,
          };
          if (Array.isArray(item.commands)) {
            const commands = [];
            for (const rawCommand of item.commands) {
              if (!rawCommand || typeof rawCommand !== 'object') continue;
              const cname =
                typeof rawCommand.name === 'string' ? rawCommand.name.trim() : '';
              if (!cname) continue;
              const command = {
                name: cname,
                title:
                  typeof rawCommand.title === 'string' && rawCommand.title.trim()
                    ? rawCommand.title.trim()
                    : cname,
              };
              if (
                typeof rawCommand.description === 'string' &&
                rawCommand.description.trim()
              ) {
                command.description = rawCommand.description.trim();
              }
              commands.push(command);
            }
            if (commands.length) participant.commands = commands;
          }
          chatParticipants.push(participant);
          addActivationEvent(`onChatParticipant:${pid}`);
        }
      }
      const menus = [];
      if (enabled && manifest.contributes && typeof manifest.contributes === 'object') {
        const rawMenus = manifest.contributes.menus;
        if (rawMenus && typeof rawMenus === 'object' && !Array.isArray(rawMenus)) {
          for (const [location, list] of Object.entries(rawMenus)) {
            if (!Array.isArray(list)) continue;
            for (const item of list) {
              if (!item || typeof item !== 'object') continue;
              const menu = { location: String(location), extension: id };
              if (typeof item.command === 'string' && item.command.trim()) {
                menu.command = item.command.trim();
              }
              if (typeof item.submenu === 'string' && item.submenu.trim()) {
                menu.submenu = item.submenu.trim();
              }
              if (!menu.command && !menu.submenu) continue;
              for (const field of ['when', 'group', 'alt']) {
                if (typeof item[field] === 'string' && item[field].trim()) {
                  menu[field] = item[field].trim();
                }
              }
              menus.push(menu);
            }
          }
        }
      }
      if (enabled && manifest.contributes && typeof manifest.contributes === 'object') {
        const rawPatterns = Array.isArray(manifest.contributes.problemPatterns)
          ? manifest.contributes.problemPatterns
          : [];
        for (const item of rawPatterns) {
          if (!item || typeof item !== 'object' || typeof item.name !== 'string') continue;
          const key = item.name.replace(/^\$/, '').trim();
          if (key) patternRegistry.set(key, item);
        }
        const rawMatchers = Array.isArray(manifest.contributes.problemMatchers)
          ? manifest.contributes.problemMatchers
          : [];
        for (const item of rawMatchers) {
          if (typeof item === 'string') {
            const key = item.replace(/^\$/, '').trim();
            if (key) matcherRegistry.set(key, { name: item });
            continue;
          }
          if (!item || typeof item !== 'object' || typeof item.name !== 'string') continue;
          const key = item.name.replace(/^\$/, '').trim();
          if (key) matcherRegistry.set(key, item);
        }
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
        viewContainers,
        views,
        keybindings,
        menus,
        languages,
        grammars,
        chatParticipants,
        enabled,
        disabled: !enabled,
        activated: false,
        failed: false,
        activating: null,
        api: undefined,
      });
    }
  }
  state.problemMatchers = matcherRegistry;
  state.problemPatterns = patternRegistry;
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

function safeStorageId(id) {
  const safe = String(id === undefined || id === null ? '' : id).replace(/[^A-Za-z0-9._-]/g, '_');
  return safe || 'extension';
}

// Stable FNV-1a 64-bit hash used to name per-workspace storage directories.
function workspaceStorageKey(root) {
  const text = String(root === undefined || root === null ? '' : root);
  const mask = 0xffffffffffffffffn;
  let hash = 0xcbf29ce484222325n;
  for (let i = 0; i < text.length; i++) {
    hash ^= BigInt(text.charCodeAt(i));
    hash = (hash * 0x100000001b3n) & mask;
  }
  return hash.toString(16).padStart(16, '0');
}

function extensionStorageRoot() {
  if (state.storageDir) return state.storageDir;
  if (!state.ephemeralStorageDir) {
    try {
      fs.mkdirSync(nodePath.join(os.tmpdir(), 'bucode-exthost'), { recursive: true });
      state.ephemeralStorageDir = fs.mkdtempSync(
        nodePath.join(os.tmpdir(), 'bucode-exthost', 'session-')
      );
    } catch (_err) {
      state.ephemeralStorageDir = nodePath.join(
        os.tmpdir(),
        'bucode-exthost',
        `ephemeral-${process.pid}`
      );
      try {
        fs.mkdirSync(state.ephemeralStorageDir, { recursive: true });
      } catch (_ignored) {
        // Fall through; storage writes are best-effort.
      }
    }
  }
  return state.ephemeralStorageDir;
}

function readJsonObject(filePath) {
  try {
    const raw = fs.readFileSync(filePath, 'utf8').replace(/^\uFEFF/, '');
    const parsed = JSON.parse(raw);
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) return parsed;
  } catch (_err) {
    // Missing or corrupt state starts fresh instead of breaking activation.
  }
  return {};
}

function writeJsonObject(filePath, data, mode) {
  fs.mkdirSync(nodePath.dirname(filePath), { recursive: true });
  const tmp = `${filePath}.${process.pid}.${Date.now()}.${Math.random().toString(16).slice(2)}.tmp`;
  const options = mode !== undefined ? { mode } : undefined;
  fs.writeFileSync(tmp, JSON.stringify(data), options);
  if (mode !== undefined) {
    try {
      fs.chmodSync(tmp, mode);
    } catch (_err) {
      // Best-effort permissions on platforms that do not support chmod.
    }
  }
  fs.renameSync(tmp, filePath);
}

function makePersistentMemento(filePath) {
  let data = readJsonObject(filePath);
  const persist = () => {
    try {
      writeJsonObject(filePath, data);
    } catch (err) {
      log(`failed to persist memento '${filePath}': ${err && err.message ? err.message : err}`);
    }
  };
  return {
    keys() {
      return Object.keys(data);
    },
    get(key, defaultValue) {
      const k = String(key);
      return Object.prototype.hasOwnProperty.call(data, k) ? data[k] : defaultValue;
    },
    update(key, value) {
      const k = String(key);
      if (value === undefined) {
        if (!Object.prototype.hasOwnProperty.call(data, k)) return Promise.resolve();
        delete data[k];
      } else {
        try {
          // Keep only values that can round-trip through JSON.
          data[k] = JSON.parse(JSON.stringify(value));
        } catch (_err) {
          data[k] = value;
        }
      }
      persist();
      return Promise.resolve();
    },
    setKeysForSync() {},
  };
}

function makeMemoryMemento() {
  const data = new Map();
  return {
    keys() {
      return Array.from(data.keys());
    },
    get(key, defaultValue) {
      return data.has(String(key)) ? data.get(String(key)) : defaultValue;
    },
    update(key, value) {
      if (value === undefined) data.delete(String(key));
      else data.set(String(key), value);
      return Promise.resolve();
    },
    setKeysForSync() {},
  };
}

function makePersistentSecrets(filePath, shim) {
  let emitter = null;
  if (shim && typeof shim.EventEmitter === 'function') {
    emitter = new shim.EventEmitter();
    let set = state.secretEmitters.get(filePath);
    if (!set) {
      set = new Set();
      state.secretEmitters.set(filePath, set);
    }
    set.add(emitter);
  }
  const persist = (data) => {
    writeJsonObject(filePath, data, 0o600);
    try {
      fs.chmodSync(filePath, 0o600);
    } catch (_err) {
      // Best-effort permissions on platforms that do not support chmod.
    }
  };
  const fire = (key) => {
    const set = state.secretEmitters.get(filePath);
    if (!set) return;
    for (const target of set) {
      try {
        target.fire({ key });
      } catch (err) {
        log(`secret change listener failed: ${err && err.message ? err.message : err}`);
      }
    }
  };
  return {
    get(key) {
      const data = readJsonObject(filePath);
      const k = String(key);
      return Promise.resolve(
        Object.prototype.hasOwnProperty.call(data, k) ? String(data[k]) : undefined
      );
    },
    store(key, value) {
      const k = String(key);
      const data = readJsonObject(filePath);
      data[k] = String(value);
      persist(data);
      fire(k);
      return Promise.resolve();
    },
    delete(key) {
      const k = String(key);
      const data = readJsonObject(filePath);
      const existed = Object.prototype.hasOwnProperty.call(data, k);
      if (existed) {
        delete data[k];
        persist(data);
        fire(k);
      }
      return Promise.resolve();
    },
    onDidChange: emitter
      ? emitter.event
      : () => ({ dispose() {} }),
  };
}

function makeExtensionContext(ext) {
  let shim;
  try {
    shim = require(SHIM_PATH);
  } catch (_err) {
    shim = undefined;
  }
  const Uri = shim && shim.Uri;
  const uriFor = (target) => (Uri && target ? Uri.file(target) : undefined);
  const root = extensionStorageRoot();
  const extId = safeStorageId(ext.id);
  const globalStoragePath = nodePath.join(root, 'globalStorage', extId);
  const workspaceStoragePath = state.workspaceRoot
    ? nodePath.join(root, 'workspaceStorage', workspaceStorageKey(state.workspaceRoot), extId)
    : undefined;
  const logPath = nodePath.join(root, 'logs', extId);
  for (const dir of [globalStoragePath, workspaceStoragePath, logPath]) {
    if (!dir) continue;
    try {
      fs.mkdirSync(dir, { recursive: true });
    } catch (_err) {
      // Extension activation continues even if a directory cannot be created.
    }
  }
  const globalState = makePersistentMemento(nodePath.join(globalStoragePath, 'state.json'));
  const workspaceState = workspaceStoragePath
    ? makePersistentMemento(nodePath.join(workspaceStoragePath, 'state.json'))
    : makeMemoryMemento();
  const secrets = makePersistentSecrets(
    nodePath.join(root, 'globalStorage', '_secrets', `${extId}.json`),
    shim
  );
  const lmAccessEmitter = shim && shim.EventEmitter ? new shim.EventEmitter() : null;
  const languageModelAccessInformation = {
    onDidChange: lmAccessEmitter
      ? lmAccessEmitter.event
      : () => ({ dispose() {} }),
    canSendRequest(chat) {
      if (!chat) return undefined;
      return true;
    },
  };
  return {
    subscriptions: [],
    extensionPath: ext.dir,
    extensionUri: uriFor(ext.dir),
    globalState,
    workspaceState,
    secrets,
    asAbsolutePath(rel) {
      return nodePath.join(ext.dir, rel);
    },
    extensionMode: 1, // vscode.ExtensionMode.Production
    globalStorageUri: uriFor(globalStoragePath),
    storageUri: uriFor(workspaceStoragePath),
    logUri: uriFor(logPath),
    globalStoragePath,
    storagePath: workspaceStoragePath,
    logPath,
    languageModelAccessInformation,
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
  const running = [];
  for (const ext of state.extensions) {
    if (ext.disabled) continue;
    const eager = ext.activationEvents.includes('*') || ext.activationEvents.includes('onStartupFinished');
    if (eager) {
      running.push(
        activateExtension(ext).catch((err) =>
          log(`startup activation error: ${err && err.stack ? err.stack : err}`)
        )
      );
    }
  }
  return Promise.all(running);
}

function chatHistoryFor(participantId) {
  let history = state.chatHistory.get(participantId);
  if (!history) {
    history = [];
    state.chatHistory.set(participantId, history);
  }
  return history;
}

function chatResultMetadata(result) {
  if (!result || typeof result !== 'object') return null;
  const metadata = result.metadata;
  if (metadata === undefined || metadata === null) return null;
  try {
    return JSON.parse(JSON.stringify(metadata));
  } catch (_err) {
    return null;
  }
}

function chatUriInfo(value) {
  if (value === undefined || value === null) {
    return { uri: undefined, text: '', args: [] };
  }
  const uri = value.uri !== undefined ? value.uri : value;
  let uriText;
  try {
    uriText = uri && typeof uri.toString === 'function' ? uri.toString() : String(uri);
  } catch (_err) {
    uriText = String(uri);
  }
  let text = '';
  try {
    text = uri && typeof uri.fsPath === 'string' && uri.fsPath ? uri.fsPath : uriText;
  } catch (_err) {
    text = uriText;
  }
  const args = [];
  const range = value && value.range && typeof value.range === 'object' ? value.range : undefined;
  if (range && range.start && typeof range.start === 'object') {
    args.push(Number(range.start.line) || 0, Number(range.start.character) || 0);
  }
  return { uri: uriText, text, args };
}

function formatChatFileTree(nodes, indent) {
  const lines = [];
  const prefix = indent || '';
  for (const node of Array.isArray(nodes) ? nodes : []) {
    if (!node || typeof node !== 'object') continue;
    lines.push(`${prefix}${node.name === undefined || node.name === null ? '' : String(node.name)}`);
    if (Array.isArray(node.children) && node.children.length) {
      lines.push(formatChatFileTree(node.children, `${prefix}  `));
    }
  }
  return lines.join('\n');
}

function chatMayHaveModel() {
  try {
    if (
      state.settings &&
      Object.keys(state.settings).some((key) => key === 'bucode.lm' || key.startsWith('bucode.lm.'))
    ) {
      return true;
    }
  } catch (_err) {
    // ignore
  }
  for (const name of [
    'BUCODE_LM_PROVIDER',
    'BUCODE_LM_BASE_URL',
    'BUCODE_LM_MODEL',
    'BUCODE_LM_MODELS',
  ]) {
    if (process.env[name]) return true;
  }
  return state.extensions.some((ext) => {
    if (!ext || ext.disabled) return false;
    const contributes = ext.manifest && ext.manifest.contributes;
    if (!contributes || typeof contributes !== 'object') return false;
    if (Array.isArray(contributes.languageModelChatProviders) && contributes.languageModelChatProviders.length) {
      return true;
    }
    return Boolean(contributes.languageModelChatProvider);
  });
}

async function resolveChatModel() {
  if (!chatMayHaveModel()) return undefined;
  try {
    if (!vscode || !vscode.lm || typeof vscode.lm.selectChatModels !== 'function') return undefined;
    const models = await Promise.race([
      vscode.lm.selectChatModels({}),
      new Promise((resolve) => {
        const timer = setTimeout(() => resolve(null), 1200);
        if (timer && typeof timer.unref === 'function') timer.unref();
      }),
    ]);
    return Array.isArray(models) && models.length ? models[0] : undefined;
  } catch (_err) {
    return undefined;
  }
}

function finishChatRequest(requestId, reqState, payload) {
  if (!reqState || reqState.done) return;
  reqState.done = true;
  state.chatRequests.delete(requestId);
  try {
    if (reqState.source && typeof reqState.source.dispose === 'function') reqState.source.dispose();
  } catch (_err) {
    // ignore
  }
  const event = {
    type: 'chatDone',
    requestId,
    ok: Boolean(payload.ok),
    cancelled: Boolean(payload.cancelled),
    metadata: payload.metadata === undefined ? null : payload.metadata,
  };
  if (payload.error !== undefined && payload.error !== null) {
    event.error = String(payload.error);
  }
  send(event);
}

function chatHistoryTurnFromRequest(prompt, command, participantId) {
  if (vscode && typeof vscode.ChatRequestTurn === 'function') {
    return new vscode.ChatRequestTurn(prompt, command, [], participantId, []);
  }
  return { prompt, command, references: [], participant: participantId, toolReferences: [] };
}

function chatHistoryTurnFromResponse(reqState, result, participantId, command) {
  const parts = [];
  if (vscode && typeof vscode.ChatResponseMarkdownPart === 'function') {
    if (typeof vscode.ChatResponseAnchorPart === 'function' && !vscode.Uri) {
      // Fall through to plain shapes below when classes are unavailable.
    }
    for (const part of reqState.contentParts) {
      if (part.kind === 'markdown') {
        parts.push(new vscode.ChatResponseMarkdownPart(part.text));
      } else if (part.kind === 'anchor') {
        const target = part.uri && vscode.Uri ? vscode.Uri.parse(part.uri) : part.uri || part.text;
        parts.push(new vscode.ChatResponseAnchorPart(target, part.text));
      } else if (part.kind === 'button') {
        const commandObj = {
          title: part.text,
          command: part.command,
          arguments: Array.isArray(part.args) ? part.args : [],
        };
        parts.push(new vscode.ChatResponseCommandButtonPart(commandObj));
      } else if (part.kind === 'filetree') {
        const base = vscode.Uri && part.uri ? vscode.Uri.parse(part.uri) : undefined;
        parts.push(new vscode.ChatResponseFileTreePart([{ name: part.text }], base));
      }
    }
    return new vscode.ChatResponseTurn(parts, result, participantId, command);
  }
  const response = reqState.contentParts.slice();
  return { response, result, participant: participantId, command };
}

function makeChatResponseStream(requestId, reqState) {
  const emitPart = (part, isContent) => {
    if (!reqState || reqState.done || reqState.cancelled) return;
    if (isContent) reqState.contentParts.push(part);
    send({ type: 'chatPart', requestId, part });
  };
  const stream = {
    markdown(value) {
      const text =
        value && typeof value === 'object' && value.value !== undefined
          ? String(value.value)
          : value === undefined || value === null
            ? ''
            : String(value);
      emitPart({ kind: 'markdown', text }, true);
    },
    anchor(value, title) {
      const info = chatUriInfo(value);
      const part = {
        kind: 'anchor',
        text: title !== undefined && title !== null && String(title) ? String(title) : info.text,
        args: info.args,
      };
      if (info.uri) part.uri = info.uri;
      emitPart(part, true);
    },
    button(command) {
      if (!command) return;
      const obj = typeof command === 'string' ? { title: command, command } : command;
      const id = obj.command !== undefined && obj.command !== null ? String(obj.command) : '';
      const title = obj.title !== undefined && obj.title !== null ? String(obj.title) : id;
      emitPart(
        {
          kind: 'button',
          command: id,
          text: title,
          args: Array.isArray(obj.arguments) ? obj.arguments : [],
        },
        true
      );
    },
    filetree(value, baseUri) {
      const text = formatChatFileTree(value, '');
      const part = { kind: 'filetree', text };
      if (baseUri !== undefined && baseUri !== null) {
        try {
          part.uri = typeof baseUri.toString === 'function' ? baseUri.toString() : String(baseUri);
        } catch (_err) {
          // ignore
        }
      }
      emitPart(part, true);
    },
    progress(value) {
      emitPart(
        { kind: 'progress', text: value === undefined || value === null ? '' : String(value) },
        false
      );
    },
    reference(value, iconPath) {
      const info = chatUriInfo(value);
      const part = { kind: 'reference', text: info.text };
      if (info.uri) part.uri = info.uri;
      if (info.args.length) part.args = info.args;
      void iconPath;
      emitPart(part, false);
    },
    push(part) {
      if (!part || typeof part !== 'object') return;
      if (vscode && typeof vscode.ChatResponseMarkdownPart === 'function' && part instanceof vscode.ChatResponseMarkdownPart) {
        stream.markdown(part.value);
      } else if (
        vscode &&
        typeof vscode.ChatResponseAnchorPart === 'function' &&
        part instanceof vscode.ChatResponseAnchorPart
      ) {
        stream.anchor(part.value, part.title);
      } else if (
        vscode &&
        typeof vscode.ChatResponseCommandButtonPart === 'function' &&
        part instanceof vscode.ChatResponseCommandButtonPart
      ) {
        stream.button(part.value);
      } else if (
        vscode &&
        typeof vscode.ChatResponseFileTreePart === 'function' &&
        part instanceof vscode.ChatResponseFileTreePart
      ) {
        stream.filetree(part.value, part.baseUri);
      } else if (
        vscode &&
        typeof vscode.ChatResponseProgressPart === 'function' &&
        part instanceof vscode.ChatResponseProgressPart
      ) {
        stream.progress(part.value);
      } else if (
        vscode &&
        typeof vscode.ChatResponseReferencePart === 'function' &&
        part instanceof vscode.ChatResponseReferencePart
      ) {
        stream.reference(part.value, part.iconPath);
      } else if (typeof part.kind === 'string') {
        if (part.kind === 'markdown') stream.markdown(part.value !== undefined ? part.value : part.text);
        else if (part.kind === 'anchor') stream.anchor(part.value || part.uri, part.title);
        else if (part.kind === 'button') stream.button(part.value || { command: part.command, title: part.text, arguments: part.args });
        else if (part.kind === 'filetree') stream.filetree(part.value, part.baseUri);
        else if (part.kind === 'progress') stream.progress(part.text !== undefined ? part.text : part.value);
        else if (part.kind === 'reference') stream.reference(part.value || part.uri, part.iconPath);
      }
    },
  };
  return stream;
}

async function resolveChatParticipant(participantId) {
  let entry = state.chatParticipants.get(participantId);
  if (entry) return entry;
  const activationEvent = `onChatParticipant:${participantId}`;
  const candidates = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      (ext.activationEvents.includes(activationEvent) ||
        (Array.isArray(ext.chatParticipants) &&
          ext.chatParticipants.some((p) => p && p.id === participantId)))
  );
  for (const ext of candidates) {
    await activateExtension(ext);
    entry = state.chatParticipants.get(participantId);
    if (entry) break;
  }
  return state.chatParticipants.get(participantId);
}

async function runChatRequest(requestId, participantId, command, prompt) {
  let source = null;
  try {
    if (vscode && typeof vscode.CancellationTokenSource === 'function') {
      source = new vscode.CancellationTokenSource();
    }
  } catch (_err) {
    source = null;
  }
  const reqState = {
    cancelled: false,
    done: false,
    source,
    contentParts: [],
  };
  state.chatRequests.set(requestId, reqState);

  let entry;
  try {
    entry = await resolveChatParticipant(participantId);
  } catch (err) {
    finishChatRequest(requestId, reqState, {
      ok: false,
      error: err && err.message ? err.message : String(err),
      metadata: null,
    });
    return;
  }
  if (reqState.done) return;
  if (!entry) {
    finishChatRequest(requestId, reqState, {
      ok: false,
      error: `chat participant '${participantId}' was not found`,
      metadata: null,
    });
    return;
  }
  if (reqState.done) return;

  const participant = entry.participant || {};
  const handler =
    typeof participant.requestHandler === 'function'
      ? participant.requestHandler
      : typeof entry.handler === 'function'
        ? entry.handler
        : undefined;
  if (!handler) {
    finishChatRequest(requestId, reqState, {
      ok: false,
      error: `chat participant '${participantId}' has no request handler`,
      metadata: null,
    });
    return;
  }

  const history = chatHistoryFor(participantId).slice();
  const model = await resolveChatModel();
  if (reqState.done) return;
  const request = {
    prompt,
    command,
    references: [],
    toolReferences: [],
    toolInvocationToken: undefined,
    model,
  };
  const context = { history };
  const stream = makeChatResponseStream(requestId, reqState);
  const token = source ? source.token : { isCancellationRequested: false };

  let result;
  let failure = null;
  try {
    result = await handler.call(participant, request, context, stream, token);
  } catch (err) {
    if (reqState.cancelled || reqState.done) return;
    if (err && err.name === 'Canceled' || (source && source.token && source.token.isCancellationRequested)) {
      finishChatRequest(requestId, reqState, {
        ok: false,
        cancelled: true,
        metadata: null,
      });
      return;
    }
    failure = err;
  }
  if (reqState.done || reqState.cancelled) return;

  if (failure) {
    const message = failure && failure.message ? failure.message : String(failure);
    finishChatRequest(requestId, reqState, { ok: false, error: message, metadata: null });
    return;
  }

  if (!result || typeof result !== 'object') result = {};
  let followups = [];
  const provider = participant.followupProvider;
  if (provider && typeof provider.provideFollowups === 'function') {
    try {
      const followupSource =
        vscode && typeof vscode.CancellationTokenSource === 'function'
          ? new vscode.CancellationTokenSource()
          : null;
      const list = await provider.provideFollowups(
        result,
        context,
        followupSource ? followupSource.token : token
      );
      if (followupSource) {
        try {
          followupSource.dispose();
        } catch (_err) {
          // ignore
        }
      }
      if (Array.isArray(list)) {
        followups = list
          .filter((item) => item && typeof item === 'object')
          .map((item) => {
            const prompt =
              item.prompt === undefined || item.prompt === null ? '' : String(item.prompt);
            const followup = {
              prompt,
              title:
                item.label !== undefined && item.label !== null && String(item.label)
                  ? String(item.label)
                  : item.title !== undefined && item.title !== null && String(item.title)
                    ? String(item.title)
                    : prompt,
            };
            if (item.participant !== undefined && item.participant !== null && item.participant !== '') {
              followup.participant = String(item.participant);
            }
            if (item.command !== undefined && item.command !== null && item.command !== '') {
              followup.command = String(item.command);
            }
            return followup;
          })
          .filter((item) => item.prompt);
      }
    } catch (err) {
      log(`chat followup provider failed: ${err && err.stack ? err.stack : err}`);
    }
  }
  if (reqState.done || reqState.cancelled) return;

  if (followups.length) {
    send({ type: 'chatFollowups', requestId, items: followups });
  }
  const metadata = chatResultMetadata(result);
  const errorDetails =
    result && result.errorDetails && typeof result.errorDetails === 'object'
      ? result.errorDetails
      : undefined;
  const errorMessage =
    errorDetails && errorDetails.message !== undefined && errorDetails.message !== null
      ? String(errorDetails.message)
      : undefined;

  try {
    const historyList = chatHistoryFor(participantId);
    historyList.push(chatHistoryTurnFromRequest(prompt, command, participantId));
    historyList.push(
      chatHistoryTurnFromResponse(
        reqState,
        result && typeof result === 'object' ? result : { metadata },
        participantId,
        command
      )
    );
    if (historyList.length > 100) historyList.splice(0, historyList.length - 100);
  } catch (_err) {
    // History bookkeeping must never fail the request.
  }

  if (errorMessage !== undefined) {
    finishChatRequest(requestId, reqState, {
      ok: false,
      error: errorMessage,
      metadata,
    });
    return;
  }
  finishChatRequest(requestId, reqState, { ok: true, metadata });
}

function handleChatRequest(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id) || 0;
  const participant = String(msg.participant === undefined || msg.participant === null ? '' : msg.participant);
  const command =
    msg.command === undefined || msg.command === null || msg.command === ''
      ? undefined
      : String(msg.command);
  const prompt = String(msg.prompt === undefined || msg.prompt === null ? '' : msg.prompt);
  runChatRequest(requestId, participant, command, prompt).catch((err) => {
    const reqState = state.chatRequests.get(requestId);
    if (reqState) {
      finishChatRequest(requestId, reqState, {
        ok: false,
        error: err && err.message ? err.message : String(err),
        metadata: null,
      });
    }
  });
}

function handleChatCancel(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id) || 0;
  const reqState = state.chatRequests.get(requestId);
  if (!reqState) return;
  reqState.cancelled = true;
  try {
    if (reqState.source && typeof reqState.source.cancel === 'function') reqState.source.cancel();
  } catch (_err) {
    // ignore
  }
  finishChatRequest(requestId, reqState, {
    ok: false,
    cancelled: true,
    metadata: null,
  });
}

// ---------------------------------------------------------------------------
// Parent -> host messages
// ---------------------------------------------------------------------------

async function handleUri(msg) {
  const uri = String(msg.uri === undefined || msg.uri === null ? '' : msg.uri);
  if (!uri) return;
  const candidates = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      ext.activationEvents.includes('onUri')
  );
  for (const ext of candidates) {
    await activateExtension(ext);
  }
  let handled = false;
  if (bridge.dispatch && typeof bridge.dispatch.handleUri === 'function') {
    handled = Boolean(bridge.dispatch.handleUri(uri));
  }
  if (!handled) {
    log(`no URI handler registered for ${uri}`);
  }
}

async function handleRestoreWebviewPanel(msg) {
  const panelId = String(msg.panelId === undefined || msg.panelId === null ? '' : msg.panelId);
  const viewType = String(msg.viewType === undefined || msg.viewType === null ? '' : msg.viewType);
  if (!panelId || !viewType) return;
  const activationEvent = `onWebviewPanel:${viewType}`;
  const candidates = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      ext.activationEvents.includes(activationEvent)
  );
  for (const ext of candidates) {
    await activateExtension(ext);
  }
  let restored = false;
  if (bridge.dispatch && typeof bridge.dispatch.restoreWebviewPanel === 'function') {
    restored = Boolean(
      await bridge.dispatch.restoreWebviewPanel(
        panelId,
        viewType,
        msg.title === undefined || msg.title === null ? '' : String(msg.title),
        msg.state
      )
    );
  }
  if (!restored) {
    log(`no webview panel serializer registered for ${viewType}`);
  }
}

async function handleOpenCustomEditor(msg) {
  const panelId = String(msg.panelId === undefined || msg.panelId === null ? '' : msg.panelId);
  const viewType = String(msg.viewType === undefined || msg.viewType === null ? '' : msg.viewType);
  const path = String(msg.path === undefined || msg.path === null ? '' : msg.path);
  if (!panelId || !viewType || !path) return;
  const activationEvent = `onCustomEditor:${viewType}`;
  const candidates = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      ext.activationEvents.includes(activationEvent)
  );
  for (const ext of candidates) {
    await activateExtension(ext);
  }
  let opened = false;
  if (bridge.dispatch && typeof bridge.dispatch.openCustomEditor === 'function') {
    opened = Boolean(
      await bridge.dispatch.openCustomEditor(
        panelId,
        viewType,
        path,
        msg.title === undefined || msg.title === null ? '' : String(msg.title)
      )
    );
  }
  if (!opened) {
    log(`no custom editor provider registered for ${viewType}`);
  }
}

async function handleLaunchTerminalProfile(msg) {
  const id = String(msg.id === undefined || msg.id === null ? '' : msg.id);
  if (!id) return;
  const activationEvent = `onTerminalProfile:${id}`;
  const candidates = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      ext.activationEvents.includes(activationEvent)
  );
  for (const ext of candidates) {
    await activateExtension(ext);
  }
  let launched = false;
  if (bridge.dispatch && typeof bridge.dispatch.launchTerminalProfile === 'function') {
    launched = Boolean(await bridge.dispatch.launchTerminalProfile(id));
  }
  if (!launched) {
    log(`no terminal profile provider registered for ${id}`);
  }
}

function handleInit(msg) {
  if (state.initialized) return;
  state.initialized = true;
  state.extensionsDirs = Array.isArray(msg.extensionsDirs)
    ? msg.extensionsDirs.filter((d) => typeof d === 'string')
    : msg.extensionsDir
      ? [String(msg.extensionsDir)]
      : [];
  state.workspaceRoot = typeof msg.workspaceRoot === 'string' && msg.workspaceRoot ? msg.workspaceRoot : null;
  state.storageDir = typeof msg.storageDir === 'string' && msg.storageDir ? msg.storageDir : null;
  state.settings = msg.settings && typeof msg.settings === 'object' && !Array.isArray(msg.settings) ? msg.settings : {};
  if (typeof msg.themeKind === 'string' && msg.themeKind) state.themeKind = msg.themeKind;
  state.workbench = msg.workbench === true;
  if (typeof msg.logLevel === 'number') state.envLogLevel = msg.logLevel;
  if (state.themeKind && bridge.dispatch && typeof bridge.dispatch.themeChanged === 'function') {
    bridge.dispatch.themeChanged(state.themeKind);
  }
  if (bridge.dispatch && typeof bridge.dispatch.logLevelChanged === 'function') {
    bridge.dispatch.logLevelChanged(state.envLogLevel);
  }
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
    viewContainers: ext.viewContainers,
    views: ext.views,
    keybindings: ext.keybindings,
    menus: ext.menus,
    languages: ext.languages,
    grammars: ext.grammars,
    chatParticipants: ext.chatParticipants,
    enabled: ext.enabled,
  }));
  const commands = [];
  for (const ext of state.extensions) {
    for (const contribution of ext.contributions) commands.push(contribution);
  }
  send({ type: 'ready', extensions, commands });

  // Eager activation runs after Ready so a broken startup extension can never
  // delay or prevent discovery/command contributions.
  state.startupActivation = Promise.resolve().then(activateStartupExtensions);
  setImmediate(activateWorkspaceContainsExtensions);
}

function reviveCommandArg(value) {
  if (Array.isArray(value)) return value.map(reviveCommandArg);
  if (!value || typeof value !== 'object') return value;
  if (value.$bucodeUri === true) {
    const components = { ...value };
    delete components.$bucodeUri;
    try {
      const shim = require(SHIM_PATH);
      if (shim && shim.Uri && typeof shim.Uri.from === 'function') {
        return shim.Uri.from(components);
      }
    } catch (_err) {
      // Fall through to a plain shape when the shim is unavailable.
    }
    return components;
  }
  const out = {};
  for (const [key, entry] of Object.entries(value)) out[key] = reviveCommandArg(entry);
  return out;
}

function handleExecuteCommand(msg) {
  const requestId = msg.id;
  const command = String(msg.command === undefined || msg.command === null ? '' : msg.command);
  const args = (Array.isArray(msg.args) ? msg.args : []).map(reviveCommandArg);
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
  const key = keyFor(msg.path);
  afterActivation([`onLanguage:${doc.languageId}`], () => {
    const latest = state.documents.get(key) || doc;
    bridge.dispatch.documentOpened(snapshotOf(latest));
    if (state.activeKey === key) {
      bridge.dispatch.activeEditorChanged(snapshotOf(latest));
    }
  });
}

function handleDidChange(msg) {
  const doc = putDocument(msg.path, undefined, msg.text, msg.version);
  bridge.dispatch.documentChanged(snapshotOf(doc));
  const key = keyFor(msg.path);
  if (state.activeKey === key) {
    bridge.dispatch.activeEditorChanged(snapshotOf(doc));
  }
}

function offsetAtTextPosition(text, position) {
  const line = Math.max(0, Number(position && position.line) || 0);
  const character = Math.max(0, Number(position && position.character) || 0);
  let offset = 0;
  let current = 0;
  while (current < line) {
    const nl = text.indexOf('\n', offset);
    if (nl === -1) return text.length;
    offset = nl + 1;
    current++;
  }
  return Math.min(offset + character, text.length);
}

function handleDidChangeIncremental(msg) {
  const key = keyFor(msg.path);
  const existing = state.documents.get(key);
  if (!existing) return;
  let text = existing.text;
  const changes = Array.isArray(msg.changes) ? msg.changes : [];
  for (const change of changes) {
    if (!change || !change.start || !change.end) continue;
    const start = offsetAtTextPosition(text, change.start);
    const end = offsetAtTextPosition(text, change.end);
    const insert = change.text === undefined || change.text === null ? '' : String(change.text);
    if (end >= start) {
      text = text.slice(0, start) + insert + text.slice(end);
    }
  }
  const doc = putDocument(msg.path, undefined, text, msg.version);
  bridge.dispatch.documentChanged(snapshotOf(doc));
  if (state.activeKey === key) {
    bridge.dispatch.activeEditorChanged(snapshotOf(doc));
  }
}

function handleDidSave(msg) {
  const existing = state.documents.get(keyFor(msg.path));
  const doc = existing ? snapshotOf(existing) : { path: msg.path, languageId: 'plaintext', version: 1, text: '' };
  bridge.dispatch.documentSaved(doc);
}

function handleDidClose(msg) {
  const key = keyFor(msg.path);
  const existing = state.documents.get(key);
  const snapshot = existing
    ? snapshotOf(existing)
    : { path: msg.path, languageId: 'plaintext', version: 1, text: '' };
  state.documents.delete(key);
  if (state.activeKey === key) {
    state.activeKey = null;
  }
  bridge.dispatch.documentClosed(snapshot);
}

function handleSetActiveEditor(msg) {
  const editor = msg.editor;
  if (!editor || !editor.path) {
    state.activeKey = null;
    bridge.dispatch.activeEditorChanged(null);
    return;
  }
  const key = keyFor(editor.path);
  const wasActive = state.activeKey === key;
  const existing = state.documents.get(key);
  const priorSelection = existing ? existing.selection : undefined;
  const incomingSelection = normalizeSelection(editor.selection);
  let doc;
  if (editor.text !== undefined && editor.text !== null) {
    doc = putDocument(
      editor.path,
      editor.languageId,
      editor.text,
      editor.version,
      incomingSelection
    );
  } else if (!existing) {
    doc = putDocument(editor.path, editor.languageId, '', editor.version, incomingSelection);
  } else if (editor.languageId !== undefined || editor.version !== undefined || incomingSelection) {
    doc = putDocument(
      editor.path,
      editor.languageId,
      existing.text,
      editor.version,
      incomingSelection !== undefined ? incomingSelection : existing.selection
    );
  } else {
    doc = existing;
  }
  const selectionChanged = wasActive && !sameSelection(priorSelection, incomingSelection ?? priorSelection);
  state.activeKey = key;
  afterActivation([`onLanguage:${doc.languageId}`], () => {
    const latest = state.documents.get(key) || doc;
    const snapshot = snapshotOf(latest);
    if (!wasActive) {
      bridge.dispatch.activeEditorChanged(snapshot);
      if (snapshot.selection) bridge.dispatch.selectionChanged(snapshot);
    } else if (selectionChanged) {
      bridge.dispatch.selectionChanged(snapshot);
    } else {
      bridge.dispatch.activeEditorChanged(snapshot);
    }
  });
}

function handleUpdateSettings(msg) {
  state.settings = msg.settings && typeof msg.settings === 'object' && !Array.isArray(msg.settings) ? msg.settings : {};
  bridge.dispatch.configurationChanged();
}

function handleAckEdit(msg) {
  const resolve = state.pendingEdits.get(msg.id);
  if (resolve) resolve(msg.ok !== false);
}

function handleAck(msg) {
  const id = typeof msg.id === 'number' ? msg.id : Number(msg.id);
  const entry = state.pendingRequests.get(id);
  if (!entry) return;
  state.pendingRequests.delete(id);
  entry.resolve(msg);
}

function handleAckSettingUpdate(msg) {
  const id = typeof msg.id === 'number' ? msg.id : Number(msg.id);
  const entry = state.pendingSettingUpdates.get(id);
  if (!entry) return;
  state.pendingSettingUpdates.delete(id);
  entry.resolve(msg);
}

function handleUiResponse(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id);
  if (!Number.isFinite(requestId)) return;
  const entry = state.pendingUi.get(requestId);
  if (!entry) return;
  state.pendingUi.delete(requestId);
  if (typeof entry === 'function') {
    entry(msg.value === undefined || msg.value === null ? undefined : msg.value);
  } else if (typeof entry.resolve === 'function') {
    entry.resolve(msg.value === undefined ? null : msg.value);
  }
}

function handleAckTask(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id);
  const resolve = state.pendingTasks.get(requestId);
  if (!resolve) return;
  state.pendingTasks.delete(requestId);
  resolve({
    ok: msg.ok !== false,
    error: msg.error === undefined || msg.error === null ? undefined : String(msg.error),
  });
}

function handleTaskEnded(msg) {
  if (bridge.dispatch && typeof bridge.dispatch.taskEnded === 'function') {
    bridge.dispatch.taskEnded(msg.executionId, msg.exitCode);
  }
}

async function handleExecuteTaskByName(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id) || 0;
  const name = String(msg.name === undefined || msg.name === null ? '' : msg.name);
  try {
    if (state.startupActivation) await state.startupActivation;
    const tasks = await vscode.tasks.fetchTasks();
    const task = (Array.isArray(tasks) ? tasks : []).find(
      (entry) => entry && String(entry.name === undefined || entry.name === null ? '' : entry.name) === name
    );
    if (!task) throw new Error(`task '${name}' not found`);
    await vscode.tasks.executeTask(task);
    send({ type: 'taskByNameResult', requestId, ok: true });
  } catch (err) {
    send({
      type: 'taskByNameResult',
      requestId,
      ok: false,
      error: err && err.message ? err.message : String(err === undefined ? 'error' : err),
    });
  }
}

async function handleDebugAdapterDescriptor(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id) || 0;
  let descriptor = null;
  let error;
  try {
    if (state.startupActivation) await state.startupActivation;
    if (bridge.dispatch && typeof bridge.dispatch.debugAdapterDescriptor === 'function') {
      const result = await bridge.dispatch.debugAdapterDescriptor(msg);
      descriptor = result === undefined ? null : result;
    }
  } catch (err) {
    error = err && err.message ? err.message : String(err === undefined ? 'error' : err);
  }
  send({
    type: 'debugAdapterDescriptorResult',
    requestId,
    descriptor,
    error,
  });
}

async function handleDebugResolveConfiguration(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id) || 0;
  let configuration = null;
  let error;
  try {
    if (state.startupActivation) await state.startupActivation;
    if (bridge.dispatch && typeof bridge.dispatch.debugResolveConfiguration === 'function') {
      const result = await bridge.dispatch.debugResolveConfiguration(msg);
      configuration = result === undefined ? null : result;
    }
  } catch (err) {
    error = err && err.message ? err.message : String(err === undefined ? 'error' : err);
  }
  send({
    type: 'debugResolveConfigurationResult',
    requestId,
    configuration,
    error,
  });
}

async function handleDebugProvideConfigurations(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id) || 0;
  let configurations = null;
  let error;
  try {
    if (state.startupActivation) await state.startupActivation;
    if (bridge.dispatch && typeof bridge.dispatch.debugProvideConfigurations === 'function') {
      const result = await bridge.dispatch.debugProvideConfigurations(msg);
      if (Array.isArray(result)) configurations = result;
    }
  } catch (err) {
    error = err && err.message ? err.message : String(err === undefined ? 'error' : err);
  }
  send({
    type: 'debugProvideConfigurationsResult',
    requestId,
    configurations,
    error,
  });
}

function handleDebugState(msg) {
  if (!bridge.dispatch || typeof bridge.dispatch.debugState !== 'function') return;
  const session = msg.activeSession && typeof msg.activeSession === 'object' ? msg.activeSession : null;
  const breakpoints = Array.isArray(msg.breakpoints) ? msg.breakpoints : [];
  const apply = () => bridge.dispatch.debugState(session, breakpoints);
  if (!session) {
    apply();
    return;
  }
  const events = ['onDebug', 'onDebugInitialConfigurations', 'onDebugDynamicConfigurations'];
  if (typeof session.type === 'string' && session.type) {
    events.push(`onDebugResolve:${session.type}`);
  }
  afterActivation(events, apply);
}


function handleProgressCancel(msg) {
  if (!bridge.dispatch || typeof bridge.dispatch.progressCancel !== 'function') return;
  bridge.dispatch.progressCancel(Number(msg.id));
}

function handleFileSystemEvent(msg) {
  const kind = String(msg.kind === undefined || msg.kind === null ? '' : msg.kind);
  const pathValue = String(msg.path === undefined || msg.path === null ? '' : msg.path);
  if (!pathValue) return;
  for (const watcher of Array.from(state.fileSystemWatchers.values())) {
    if (kind === 'create' && watcher.ignoreCreate) continue;
    if (kind === 'change' && watcher.ignoreChange) continue;
    if (kind === 'delete' && watcher.ignoreDelete) continue;
    if (!fileWatcherMatches(watcher, pathValue)) continue;
    if (bridge.dispatch && typeof bridge.dispatch.fileSystemWatcherEvent === 'function') {
      bridge.dispatch.fileSystemWatcherEvent(watcher.id, kind, pathValue);
    }
  }
}

function handleSetThemeKind(msg) {
  state.themeKind = typeof msg.kind === 'string' && msg.kind ? msg.kind : 'dark';
  if (bridge.dispatch && typeof bridge.dispatch.themeChanged === 'function') {
    bridge.dispatch.themeChanged(state.themeKind);
  }
}

function handleSetLogLevel(msg) {
  const level = Number(msg.level);
  if (!Number.isFinite(level)) return;
  state.envLogLevel = level;
  if (bridge.dispatch && typeof bridge.dispatch.logLevelChanged === 'function') {
    bridge.dispatch.logLevelChanged(level);
  }
}

function handleAckDebug(msg) {
  const entry = state.pendingDebug.get(msg.id);
  if (!entry) return;
  state.pendingDebug.delete(msg.id);
  clearTimeout(entry.timer);
  if (entry.kind === 'startDebugging') {
    if (msg.error) log(`startDebugging: ${msg.error}`);
    entry.resolve(msg.ok === true);
    return;
  }
  if (!msg.ok) {
    entry.reject(new Error(msg.error || `${entry.kind} failed`));
    return;
  }
  if (entry.kind === 'addBreakpoints' || entry.kind === 'removeBreakpoints') {
    if (
      Array.isArray(msg.breakpoints) &&
      bridge.dispatch &&
      typeof bridge.dispatch.debugBreakpoints === 'function'
    ) {
      bridge.dispatch.debugBreakpoints(msg.breakpoints);
    }
    entry.resolve(true);
    return;
  }
  if (entry.kind === 'stopDebugging') {
    entry.resolve();
    return;
  }
  entry.resolve(true);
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
      case 'didChangeIncremental':
        handleDidChangeIncremental(msg);
        break;
      case 'didSave':
        handleDidSave(msg);
        break;
      case 'didClose':
        handleDidClose(msg);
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
      case 'ack':
        handleAck(msg);
        break;
      case 'ackSettingUpdate':
        handleAckSettingUpdate(msg);
        break;
      case 'uiResponse':
        handleUiResponse(msg);
        break;
      case 'ackTask':
        handleAckTask(msg);
        break;
      case 'taskEnded':
        handleTaskEnded(msg);
        break;
      case 'executeTaskByName':
        handleExecuteTaskByName(msg);
        break;
      case 'taskInput':
        if (bridge.dispatch && typeof bridge.dispatch.taskInput === 'function') {
          bridge.dispatch.taskInput(String(msg.executionId || ''), String(msg.data || ''));
        }
        break;
      case 'debugTrackerMessage':
        if (bridge.dispatch && typeof bridge.dispatch.debugTrackerMessage === 'function') {
          bridge.dispatch.debugTrackerMessage(
            String(msg.sessionId === undefined || msg.sessionId === null ? '' : msg.sessionId),
            String(msg.direction === undefined || msg.direction === null ? '' : msg.direction),
            msg.message
          );
        }
        break;
      case 'debugTrackerExit':
        if (bridge.dispatch && typeof bridge.dispatch.debugTrackerExit === 'function') {
          bridge.dispatch.debugTrackerExit(
            String(msg.sessionId === undefined || msg.sessionId === null ? '' : msg.sessionId),
            typeof msg.code === 'number' ? msg.code : undefined
          );
        }
        break;
      case 'debugCustomEvent':
        if (bridge.dispatch && typeof bridge.dispatch.debugCustomEvent === 'function') {
          bridge.dispatch.debugCustomEvent(
            String(msg.sessionId === undefined || msg.sessionId === null ? '' : msg.sessionId),
            String(msg.event === undefined || msg.event === null ? '' : msg.event),
            msg.body
          );
        }
        break;
      case 'debugConsoleAppend':
        if (bridge.dispatch && typeof bridge.dispatch.debugConsoleAppend === 'function') {
          bridge.dispatch.debugConsoleAppend(
            msg.sessionId === undefined || msg.sessionId === null ? undefined : String(msg.sessionId),
            String(msg.text === undefined || msg.text === null ? '' : msg.text),
            Boolean(msg.newline)
          );
        }
        break;
      case 'debugProvideConfigurations':
        handleDebugProvideConfigurations(msg);
        break;
      case 'debugResolveConfiguration':
        handleDebugResolveConfiguration(msg);
        break;
      case 'debugAdapterDescriptor':
        handleDebugAdapterDescriptor(msg);
        break;
      case 'debugState':
        handleDebugState(msg);
        break;
      case 'ackDebug':
        handleAckDebug(msg);
        break;
      case 'progressCancel':
        handleProgressCancel(msg);
        break;
      case 'setThemeKind':
        handleSetThemeKind(msg);
        break;
      case 'fileSystemEvent':
        handleFileSystemEvent(msg);
        break;
      case 'setLogLevel':
        handleSetLogLevel(msg);
        break;
      case 'getTreeChildren':
        handleGetTreeChildren(msg);
        break;
      case 'webviewMessage':
        handleWebviewMessage(msg);
        break;
      case 'disposeWebview':
        handleDisposeWebview(msg);
        break;
      case 'resolveWebviewView':
        handleResolveWebviewView(msg);
        break;
      case 'webviewViewMessage':
        handleWebviewViewMessage(msg);
        break;
      case 'handleUri':
        handleUri(msg);
        break;
      case 'restoreWebviewPanel':
        handleRestoreWebviewPanel(msg);
        break;
      case 'openCustomEditor':
        handleOpenCustomEditor(msg);
        break;
      case 'launchTerminalProfile':
        handleLaunchTerminalProfile(msg);
        break;
      case 'terminalPtyOpen':
        if (bridge.dispatch && typeof bridge.dispatch.terminalPtyOpen === 'function') {
          bridge.dispatch.terminalPtyOpen(
            Number(msg.id) || 0,
            Number(msg.rows) || 0,
            Number(msg.cols) || 0
          );
        }
        break;
      case 'terminalPtyInput':
        if (bridge.dispatch && typeof bridge.dispatch.terminalPtyInput === 'function') {
          bridge.dispatch.terminalPtyInput(
            Number(msg.id) || 0,
            String(msg.data === undefined || msg.data === null ? '' : msg.data)
          );
        }
        break;
      case 'terminalPtyResize':
        if (bridge.dispatch && typeof bridge.dispatch.terminalPtyResize === 'function') {
          bridge.dispatch.terminalPtyResize(
            Number(msg.id) || 0,
            Number(msg.rows) || 0,
            Number(msg.cols) || 0
          );
        }
        break;
      case 'terminalPtyClose':
        if (bridge.dispatch && typeof bridge.dispatch.terminalPtyClose === 'function') {
          bridge.dispatch.terminalPtyClose(Number(msg.id) || 0);
        }
        break;
      case 'languageRequest':
        handleLanguageRequest(msg);
        break;
      case 'chatRequest':
        handleChatRequest(msg);
        break;
      case 'chatCancel':
        handleChatCancel(msg);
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
