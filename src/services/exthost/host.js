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
  languageProviders: new Map(), // providerId -> { id, kind, selector, provider, token, extra }
  themeKind: 'dark',
  envLogLevel: 3,
  sessionId: `bucode-${process.pid}-${Date.now()}`,
  machineId: 'bucode-local',
  nextLanguageProviderId: 1,
  nextWebviewId: 1,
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
  return markdownText(value);
}

function normalizeSignatureHelpResult(value) {
  if (!value || typeof value !== 'object' || !Array.isArray(value.signatures)) return null;
  const signatures = [];
  for (const item of value.signatures) {
    if (!item || typeof item !== 'object') continue;
    const label = item.label === undefined || item.label === null ? '' : String(item.label);
    if (!label) continue;
    const parameters = [];
    if (Array.isArray(item.parameters)) {
      for (const param of item.parameters) {
        if (param === undefined || param === null) continue;
        const rawLabel = typeof param === 'object' ? param.label : param;
        const labelValue = Array.isArray(rawLabel)
          ? [Number(rawLabel[0]) || 0, Number(rawLabel[1]) || 0]
          : rawLabel === undefined || rawLabel === null ? '' : String(rawLabel);
        parameters.push({
          label: labelValue,
          documentation: normalizeProviderContents(
            typeof param === 'object' ? param.documentation : undefined
          ),
        });
      }
    }
    const signature = {
      label,
      documentation: normalizeProviderContents(item.documentation),
      parameters,
    };
    if (typeof item.activeParameter === 'number') signature.activeParameter = item.activeParameter;
    signatures.push(signature);
  }
  if (signatures.length === 0) return null;
  let activeSignature = Number(value.activeSignature);
  if (!Number.isFinite(activeSignature) || activeSignature < 0 || activeSignature >= signatures.length) {
    activeSignature = 0;
  }
  let activeParameter = Number(value.activeParameter);
  if (!Number.isFinite(activeParameter) || activeParameter < 0) activeParameter = 0;
  return {
    signatures,
    activeSignature: Math.trunc(activeSignature),
    activeParameter: Math.trunc(activeParameter),
  };
}

function normalizeInlayHintLabel(label) {
  if (typeof label === 'string') return label;
  if (Array.isArray(label)) {
    return label
      .map((part) => {
        if (typeof part === 'string') return part;
        if (part && typeof part === 'object' && part.value !== undefined) return String(part.value);
        return '';
      })
      .join('');
  }
  if (label && typeof label === 'object' && label.value !== undefined) return String(label.value);
  return label === undefined || label === null ? '' : String(label);
}

function normalizeInlayHintsResult(value) {
  let raw = value;
  if (raw && typeof raw === 'object' && !Array.isArray(raw) && Array.isArray(raw.hints)) {
    raw = raw.hints;
  }
  if (!Array.isArray(raw)) return [];
  const out = [];
  for (const item of raw) {
    if (!item || typeof item !== 'object' || !item.position) continue;
    const label = normalizeInlayHintLabel(item.label);
    if (!label) continue;
    const line = Number(item.position.line);
    const character = Number(item.position.character);
    if (!Number.isFinite(line) || !Number.isFinite(character) || line < 0 || character < 0) continue;
    const hint = { position: { line: Math.trunc(line), character: Math.trunc(character) }, label };
    if (typeof item.kind === 'number') hint.kind = item.kind;
    if (item.paddingLeft !== undefined) hint.paddingLeft = Boolean(item.paddingLeft);
    if (item.paddingRight !== undefined) hint.paddingRight = Boolean(item.paddingRight);
    if (item.tooltip !== undefined && item.tooltip !== null) {
      const tooltip = normalizeProviderContents(item.tooltip);
      if (tooltip) hint.tooltip = tooltip;
    }
    out.push(hint);
    if (out.length >= 10000) break;
  }
  return out;
}

function normalizeCodeLensItem(item) {
  if (!item || typeof item !== 'object' || !item.range) return null;
  let command = item.command;
  if (typeof command === 'string') command = { title: command, command };
  if (!command || typeof command !== 'object') return null;
  if (command.command === undefined || command.command === null || String(command.command) === '') {
    return null;
  }
  const id = String(command.command);
  const title =
    command.title === undefined || command.title === null || String(command.title) === ''
      ? id
      : String(command.title);
  const args = Array.isArray(command.arguments) ? command.arguments.slice() : [];
  return {
    range: lspRange(item.range),
    command: { title, command: id, arguments: args },
  };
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
    case 'formatting':
    case 'rangeFormatting':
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
    case 'foldingRange': {
      const out = [];
      for (const result of results) {
        if (!Array.isArray(result)) continue;
        for (const item of result) {
          if (!item || typeof item !== 'object') continue;
          const start = Number(item.start);
          const end = Number(item.end);
          if (!Number.isFinite(start) || !Number.isFinite(end)) continue;
          const normalized = { start: Math.trunc(start), end: Math.trunc(end) };
          if (item.kind !== undefined && item.kind !== null) {
            normalized.kind =
              typeof item.kind === 'object' && item.kind.value !== undefined
                ? String(item.kind.value)
                : String(item.kind);
          }
          if (item.collapsedText !== undefined && item.collapsedText !== null) {
            normalized.collapsedText = String(item.collapsedText);
          }
          out.push(normalized);
        }
      }
      return out;
    }
    case 'signatureHelp':
      for (const result of results) {
        const normalized = normalizeSignatureHelpResult(result);
        if (normalized) return normalized;
      }
      return null;
    case 'inlayHint': {
      const hints = [];
      for (const result of results) {
        for (const hint of normalizeInlayHintsResult(result)) {
          hints.push(hint);
          if (hints.length >= 10000) break;
        }
      }
      return { hints };
    }
    case 'codeLens': {
      const lenses = [];
      for (const result of results) {
        const list = Array.isArray(result) ? result : result && Array.isArray(result.lenses) ? result.lenses : [];
        for (const item of list) {
          const normalized = normalizeCodeLensItem(item);
          if (normalized) lenses.push(normalized);
          if (lenses.length >= 5000) break;
        }
      }
      return { lenses };
    }
    case 'semanticTokens': {
      const tokens = [];
      for (const result of results) {
        const list = Array.isArray(result) ? result : result && Array.isArray(result.tokens) ? result.tokens : [];
        for (const token of list) {
          if (!token || typeof token !== 'object') continue;
          tokens.push(token);
          if (tokens.length >= 100000) break;
        }
      }
      return { tokens };
    }
    default:
      return null;
  }
}

function callLanguageProvider(reg, vscode, document, position, range, msg, token) {
  const provider = reg.provider;
  switch (reg.kind) {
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
      return provider.provideHover(document, position, token);
    case 'definition':
      return provider.provideDefinition(document, position, token);
    case 'references':
      return provider.provideReferences(document, position, { includeDeclaration: true }, token);
    case 'documentSymbol':
      return provider.provideDocumentSymbols(document, token);
    case 'formatting': {
      const options = msg.context && typeof msg.context.options === 'object'
        ? msg.context.options
        : { tabSize: 4, insertSpaces: true };
      return provider.provideDocumentFormattingEdits(document, options, token);
    }
    case 'rangeFormatting': {
      const options = msg.context && typeof msg.context.options === 'object'
        ? msg.context.options
        : { tabSize: 4, insertSpaces: true };
      return provider.provideDocumentRangeFormattingEdits(document, range, options, token);
    }
    case 'codeAction': {
      const context = {
        diagnostics: Array.isArray(msg.context && msg.context.diagnostics) ? msg.context.diagnostics : [],
        triggerKind: msg.context && msg.context.triggerKind ? msg.context.triggerKind : 1,
        only: msg.context && msg.context.only,
      };
      return provider.provideCodeActions(document, range, context, token);
    }
    case 'rename':
      return provider.provideRenameEdits(document, position, String(msg.newName || ''), token);
    case 'foldingRange':
      return provider.provideFoldingRanges
        ? provider.provideFoldingRanges(document, { rangeLimit: 5000 }, token)
        : undefined;
    case 'signatureHelp': {
      const context = {
        triggerKind: typeof msg.triggerKind === 'number' ? msg.triggerKind : 1,
        triggerCharacter: msg.triggerCharacter,
        isRetrigger: Boolean(msg.context && msg.context.isRetrigger),
      };
      return provider.provideSignatureHelp(document, position, token, context);
    }
    case 'inlayHint': {
      const lastLine = Math.max(0, document.lineCount - 1);
      const fullRange = new vscode.Range(0, 0, lastLine, document.lineAt(lastLine).text.length);
      return provider.provideInlayHints
        ? provider.provideInlayHints(document, fullRange, token)
        : undefined;
    }
    case 'codeLens':
      return (async () => {
        if (typeof provider.provideCodeLenses !== 'function') return [];
        const list = await provider.provideCodeLenses(document, token);
        if (!Array.isArray(list)) return [];
        const out = [];
        for (let item of list) {
          if (typeof provider.resolveCodeLens === 'function') {
            try {
              if (item && (!item.command || item.command.command === undefined)) {
                const resolved = await provider.resolveCodeLens(item, token);
                if (resolved) item = resolved;
              }
            } catch (err) {
              log(`code lens resolve failed: ${err && err.message ? err.message : err}`);
            }
          }
          out.push(item);
          if (out.length >= 5000) break;
        }
        return out;
      })();
    case 'semanticTokens': {
      const legend = reg.extra && reg.extra.legend ? reg.extra.legend : {};
      const lastLine = Math.max(0, document.lineCount - 1);
      const fullRange = new vscode.Range(0, 0, lastLine, document.lineAt(lastLine).text.length);
      return (async () => {
        let result;
        if (!(reg.extra && reg.extra.range) && typeof provider.provideDocumentSemanticTokens === 'function') {
          result = await provider.provideDocumentSemanticTokens(document, token);
        } else if (typeof provider.provideDocumentRangeSemanticTokens === 'function') {
          result = await provider.provideDocumentRangeSemanticTokens(document, fullRange, token);
        } else {
          return [];
        }
        return decodeSemanticTokensResult(result, legend);
      })();
    }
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
    const document = await vscode.workspace.openTextDocument(path);
    if (document && languageId && document.languageId !== languageId) {
      document.languageId = languageId;
    }
    const providers = [];
    for (const reg of state.languageProviders.values()) {
      if (reg.kind !== kind) continue;
      let score = 0;
      try {
        score = vscode.languages.match(reg.selector, document);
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
          callLanguageProvider(reg, vscode, document, position, range, msg, source.token),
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
  terminalSendText(id, text, addNewLine) {
    send({
      type: 'terminalSendText',
      id: String(id),
      text: String(text),
      addNewLine: addNewLine !== false,
    });
  },
  terminalShow(id, preserveFocus) {
    send({ type: 'terminalShow', id: String(id), preserveFocus: Boolean(preserveFocus) });
  },
  terminalHide(id) {
    send({ type: 'terminalHide', id: String(id) });
  },
  terminalDispose(id) {
    send({ type: 'terminalDispose', id: String(id) });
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
  dispatch: {
    activeEditorChanged() {},
    configurationChanged() {},
    documentOpened() {},
    documentChanged() {},
    documentSaved() {},
    selectionChanged() {},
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
  state.storageDir = typeof msg.storageDir === 'string' && msg.storageDir ? msg.storageDir : null;
  state.settings = msg.settings && typeof msg.settings === 'object' && !Array.isArray(msg.settings) ? msg.settings : {};
  if (typeof msg.themeKind === 'string' && msg.themeKind) state.themeKind = msg.themeKind;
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
      case 'languageRequest':
        handleLanguageRequest(msg);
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
