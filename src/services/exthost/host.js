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
import { fileURLToPath, pathToFileURL } from 'node:url';
import nodePath from 'node:path';
import os from 'node:os';
import fs from 'node:fs';
import readline from 'node:readline';
import { AsyncLocalStorage } from 'node:async_hooks';

const require = createRequire(import.meta.url);

// Extensions expect VS Code's localization configuration at module load time
// (e.g. `JSON.parse(process.env.VSCODE_NLS_CONFIG).locale`). Derive a minimal
// valid config from the process locale when the parent did not provide one.
if (!process.env.VSCODE_NLS_CONFIG) {
  const rawLocale = process.env.LC_ALL || process.env.LC_MESSAGES || process.env.LANG || 'en';
  let locale = String(rawLocale).split('.')[0].replace(/_/g, '-') || 'en';
  if (locale === 'C' || locale === 'POSIX' || !/^[A-Za-z]{2,3}(?:-[A-Za-z0-9]+)*$/.test(locale)) {
    locale = 'en';
  }
  process.env.VSCODE_NLS_CONFIG = JSON.stringify({
    locale,
    userLocale: locale,
    osLocale: locale,
    resolvedLanguage: locale,
    defaultLanguage: 'en',
    availableLanguages: {},
  });
}

const HOST_DIR =
  import.meta.dir || nodePath.dirname(decodeURIComponent(new URL(import.meta.url).pathname));
const SHIM_PATH = nodePath.join(HOST_DIR, 'vscode-shim.js');
// Private VS Code-shaped app root staged by src/services/exthost.rs. Only
// these bucode-owned placeholder files are exposed to extensions as the app
// installation, never a real VS Code install.
const APP_ROOT = nodePath.join(HOST_DIR, 'app');
const APP_OUT = nodePath.join(APP_ROOT, 'out');
globalThis._VSCODE_FILE_ROOT = APP_OUT;

const rawStdoutWrite = process.stdout.write.bind(process.stdout);
const nodeUtil = require('node:util');

let hostShuttingDown = false;
let shutdownStarted = false;
let exitIssued = false;

function describeError(err) {
  try {
    if (err && typeof err === 'object' && 'message' in err) return String(err.message);
    return String(err);
  } catch (_err) {
    return 'unknown error';
  }
}

function logShutdownError(message) {
  try {
    process.stderr.write(`[bucode exthost] ${String(message)}\n`);
  } catch (_err) {
    // stderr may already be closed.
  }
}

function writeProtocolLine(line) {
  try {
    const result = rawStdoutWrite(line);
    return result !== false;
  } catch (err) {
    logShutdownError(`stdout write failed: ${describeError(err)}`);
    return false;
  }
}

function send(event) {
  if (hostShuttingDown) return false;
  let line;
  try {
    const json = JSON.stringify(event);
    if (typeof json !== 'string') return false;
    line = `${json}\n`;
  } catch (err) {
    // Serialization failures must never recurse through log()/send().
    const fallback = JSON.stringify({
      type: 'log',
      message: `failed to serialize host event: ${describeError(err)}`,
    });
    writeProtocolLine(`${fallback}\n`);
    return false;
  }
  return writeProtocolLine(line);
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
  shuttingDown: false,
  extensionsDirs: [],
  workspaceRoot: null,
  settings: {},
  confirmedSettings: {},
  settingsSnapshotCounter: 0,
  configDefaults: {}, // full setting key -> contributed default
  configMeta: {}, // full setting key -> contributed schema/metadata
  languageConfigDefaults: {}, // languageId -> { full key -> default }
  contextKeys: {}, // dynamically set context keys (setContext command)
  publishedConfigKeys: {}, // config.<key> context keys sent to the workbench
  problemMatchers: new Map(),
  problemPatterns: new Map(),
  disabledExtensions: new Set(),
  documents: new Map(), // key -> { path, languageId, version, text }
  activeKey: null,
  extensions: [],
  commands: new Map(), // id -> { handler, token, owner, previous }
  failedCommands: new Map(), // command id -> extension id that failed while owning it
  pendingEdits: new Map(), // requestId -> resolve(ok)
  pendingRequests: new Map(), // requestId -> { resolve, timer, fallback }
  pendingSettingUpdates: new Map(), // requestId -> { key, value, isRemove, resolve, reject, timer, ... }
  pendingDebug: new Map(), // requestId -> { kind, resolve, reject, timer }
  pendingUi: new Map(), // requestId -> { resolve, cleanup }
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

// Tracks which extension is currently loading/activating so commands it
// registers can be attributed and cleaned up if activation fails.
const extensionOwner = new AsyncLocalStorage();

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

function resolveExtensionResource(extensionDir, rawPath) {
  if (typeof rawPath !== 'string' || !rawPath.trim()) return null;
  const base = nodePath.resolve(extensionDir);
  const resolved = nodePath.resolve(base, rawPath.trim());
  const rel = nodePath.relative(base, resolved);
  if (!rel || rel === '..' || rel.startsWith(`..${nodePath.sep}`) || nodePath.isAbsolute(rel)) {
    return null;
  }
  try {
    const realBase = fs.realpathSync(base);
    const realTarget = fs.realpathSync(resolved);
    const realRel = nodePath.relative(realBase, realTarget);
    if (
      !realRel ||
      realRel === '..' ||
      realRel.startsWith(`..${nodePath.sep}`) ||
      nodePath.isAbsolute(realRel)
    ) {
      return null;
    }
  } catch (_err) {
    // Missing target: keep lexically contained path; Rust read will fail.
  }
  return resolved;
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
  // base still get a chance to match the full path. Relative patterns must
  // not match paths outside the workspace/base directory.
  if (!base || watcher.pattern.startsWith('/')) {
    if (regex.test(full)) return true;
  }
  return false;
}

// Stream workspace entries to workspaceContains matchers without building or
// sorting the full list; `visit` returns true to stop once all candidates match.
async function walkWorkspaceEntries(root, visit) {
  const limit = 20000;
  let count = 0;
  let stop = false;
  const walk = async (dir, relBase) => {
    if (stop || count >= limit) return;
    let dirents;
    try {
      dirents = await fs.promises.readdir(dir, { withFileTypes: true });
    } catch (_err) {
      return;
    }
    for (const entry of dirents) {
      if (stop || count >= limit) return;
      const name = String(entry.name);
      if (name === '.git' || name === 'node_modules') continue;
      const rel = relBase ? `${relBase}/${name}` : name;
      let full = null;
      let isDir = false;
      let isFile = false;
      try {
        isDir = entry.isDirectory();
        isFile = entry.isFile();
        if (entry.isSymbolicLink()) {
          full = nodePath.join(dir, name);
          const stat = await fs.promises.stat(full);
          isFile = stat.isFile();
          // Do not follow directory symlinks to avoid cycles.
        }
      } catch (_err) {
        continue;
      }
      if (!isDir && !isFile) continue;
      count++;
      if (visit(rel)) {
        stop = true;
        return;
      }
      if (isDir) {
        count++;
        if (visit(`${rel}/`)) {
          stop = true;
          return;
        }
        if (full === null) full = nodePath.join(dir, name);
        await walk(full, rel);
        if (stop) return;
      }
    }
  };
  await walk(root, '');
}

async function activateWorkspaceContainsExtensions() {
  if (!state.workspaceRoot) return;
  const patternCache = new Map();
  const candidates = [];
  for (const ext of state.extensions) {
    if (ext.disabled || ext.activated || ext.failed) continue;
    const patterns = [];
    for (const event of ext.activationEvents) {
      if (typeof event !== 'string' || !event.startsWith('workspaceContains:')) continue;
      const pattern = event.slice('workspaceContains:'.length).trim();
      if (!pattern) continue;
      let re = patternCache.get(pattern);
      if (!re) {
        re = globToRegExp(pattern);
        patternCache.set(pattern, re);
      }
      if (!patterns.includes(re)) patterns.push(re);
    }
    if (patterns.length > 0) {
      const matcher =
        patterns.length === 1
          ? patterns[0]
          : new RegExp(patterns.map((re) => re.source).join('|'), 'i');
      candidates.push({ ext, matcher, matched: false });
    }
  }
  if (candidates.length === 0) return;
  let remaining = candidates.length;
  await walkWorkspaceEntries(state.workspaceRoot, (entry) => {
    if (hostShuttingDown) return true;
    for (const candidate of candidates) {
      if (!candidate.matched && candidate.matcher.test(entry)) {
        candidate.matched = true;
        remaining--;
      }
    }
    return remaining === 0;
  });
  if (hostShuttingDown) return;
  for (const candidate of candidates) {
    if (!candidate.matched) continue;
    activateExtension(candidate.ext).catch((err) =>
      log(`workspaceContains activation error: ${err && err.stack ? err.stack : err}`)
    );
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
    let settled = false;
    const finish = (ok, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      state.pendingDebug.delete(requestId);
      if (ok) resolve(value);
      else reject(value instanceof Error ? value : new Error(String(value || 'error')));
    };
    const timer = setTimeout(() => {
      finish(false, new Error(`debug request '${kind}' timed out`));
    }, DEBUG_REQUEST_TIMEOUT_MS);
    if (timer && typeof timer.unref === 'function') timer.unref();
    const entry = { kind, timer, resolve: (value) => finish(true, value), reject: (err) => finish(false, err) };
    state.pendingDebug.set(requestId, entry);
    try {
      const sent = sendMessage();
      if (sent === false) throw new Error(`failed to send debug request '${kind}'`);
    } catch (err) {
      // A failed write must still settle the promise so extensions never hang.
      finish(false, err instanceof Error ? err : new Error(String(err === undefined ? 'error' : err)));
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

function snapshotOf(doc, contentChanges) {
  if (!doc) return undefined;
  const snapshot = {
    path: doc.path,
    languageId: doc.languageId,
    version: doc.version,
    text: doc.text,
  };
  if (doc.selection) snapshot.selection = doc.selection;
  if (Array.isArray(contentChanges)) snapshot.contentChanges = contentChanges;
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
  const nextText =
    text === undefined || text === null ? (existing ? existing.text : '') : String(text);
  const doc = {
    path: pathValue === undefined || pathValue === null ? (existing ? existing.path : '') : pathValue,
    languageId: languageId !== undefined ? languageId : existing ? existing.languageId : 'plaintext',
    version: typeof version === 'number' ? version : existing ? existing.version : 1,
    text: nextText,
    selection:
      selection !== undefined
        ? normalizeSelection(selection)
        : existing && existing.selection
          ? existing.selection
          : undefined,
  };
  // Keep the incremental line index across metadata-only document updates
  // (for example setActiveEditor selection updates) while the text is unchanged.
  if (existing && existing._lineStarts && existing.text === nextText) {
    doc._lineStarts = existing._lineStarts;
  }
  state.documents.set(key, doc);
  return doc;
}

function requestWithAck(requestId, event, fallback, timeoutMs) {
  return new Promise((resolve) => {
    let settled = false;
    const fallbackValue = () => (typeof fallback === 'function' ? fallback() : fallback);
    const finish = (msg) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      state.pendingRequests.delete(requestId);
      resolve(msg && typeof msg === 'object' ? msg : { ok: false });
    };
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      state.pendingRequests.delete(requestId);
      resolve(fallbackValue());
    }, timeoutMs || 2000);
    if (timer && typeof timer.unref === 'function') timer.unref();
    const entry = {
      timer,
      resolve: finish,
      fallbackValue,
      abort() {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        state.pendingRequests.delete(requestId);
        resolve(fallbackValue());
      },
    };
    state.pendingRequests.set(requestId, entry);
    if (!send(event)) entry.abort();
  });
}

function requestEditWithAck(requestId, event) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (ok) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      state.pendingEdits.delete(requestId);
      resolve(Boolean(ok));
    };
    const timer = setTimeout(() => {
      finish(true);
    }, 500);
    if (timer && typeof timer.unref === 'function') timer.unref();
    const entry = {
      timer,
      resolve(ok) {
        finish(ok);
      },
    };
    state.pendingEdits.set(requestId, entry);
    if (!send(event)) finish(false);
  });
}

function createPendingUiEntry(requestId, resolveValue, token, cancelValue, legacy) {
  let settled = false;
  let subscription = null;
  const entry = {
    legacy: Boolean(legacy),
    cancelValue,
    settled: false,
    cleanup() {
      if (!subscription) return;
      const sub = subscription;
      subscription = null;
      try {
        if (typeof sub.dispose === 'function') sub.dispose();
        else if (typeof sub === 'function') sub();
      } catch (_err) {
        // Cancellation subscriptions are best-effort.
      }
    },
    resolve(value) {
      if (settled) return;
      settled = true;
      entry.settled = true;
      entry.cleanup();
      const current = state.pendingUi.get(requestId);
      if (current === entry) state.pendingUi.delete(requestId);
      resolveValue(value);
    },
    cancel() {
      entry.resolve(cancelValue);
    },
  };
  state.pendingUi.set(requestId, entry);
  if (token && typeof token === 'object') {
    let cancelled = false;
    try {
      cancelled = token.isCancellationRequested === true;
    } catch (_err) {
      cancelled = false;
    }
    if (!settled && !cancelled && typeof token.onCancellationRequested === 'function') {
      try {
        const disposable = token.onCancellationRequested(() => entry.cancel());
        const sub =
          disposable && typeof disposable.dispose === 'function'
            ? disposable
            : typeof disposable === 'function'
              ? { dispose: disposable }
              : null;
        if (sub) {
          if (settled) {
            // The token may have invoked the callback synchronously during
            // registration, in which case cleanup already ran before the
            // subscription was available; dispose it immediately.
            try {
              sub.dispose();
            } catch (_err) {
              // Cancellation subscriptions are best-effort.
            }
          } else {
            subscription = sub;
          }
        }
        try {
          cancelled = token.isCancellationRequested === true;
        } catch (_err) {
          // ignore
        }
      } catch (_err) {
        // A malformed token should not break the UI request.
      }
    }
    if (cancelled) entry.cancel();
  }
  return entry;
}

function pendingUiRequest(requestId, event, token, cancelValue, legacy) {
  return new Promise((resolve) => {
    const entry = createPendingUiEntry(requestId, resolve, token, cancelValue, legacy);
    if (entry.settled) return;
    if (!send(event)) entry.cancel();
  });
}

// ---------------------------------------------------------------------------
// Tree views and webview panels
// ---------------------------------------------------------------------------

function treeIconToString(iconPath) {
  if (iconPath === undefined || iconPath === null) return undefined;
  if (
    typeof iconPath === 'object' &&
    typeof iconPath.id === 'string' &&
    iconPath.id.trim() &&
    typeof iconPath.fsPath !== 'string' &&
    typeof iconPath.path !== 'string'
  ) {
    return `$(${iconPath.id.trim()})`;
  }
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

const UNSAFE_OBJECT_KEYS = new Set(['__proto__', 'constructor', 'prototype']);

function isUnsafeKey(key) {
  const text = String(key === undefined || key === null ? '' : key);
  if (!text) return false;
  return text.split('.').some((part) => UNSAFE_OBJECT_KEYS.has(part));
}

function defineSafeKey(target, key, value) {
  if (!target || typeof target !== 'object') return false;
  const name = String(key);
  if (UNSAFE_OBJECT_KEYS.has(name)) return false;
  Object.defineProperty(target, name, {
    value,
    writable: true,
    enumerable: true,
    configurable: true,
  });
  return true;
}

function sanitizeJsonValue(value, seen, depth) {
  if (value === null) return null;
  const kind = typeof value;
  if (kind === 'string' || kind === 'boolean') return value;
  if (kind === 'number') return Number.isFinite(value) ? value : null;
  if (kind !== 'object') return undefined;
  const visited = seen || new Set();
  const level = depth === undefined ? 0 : depth;
  if (level > 512) return undefined;
  if (visited.has(value)) return undefined;
  visited.add(value);
  try {
    let toJSON = null;
    if (!Array.isArray(value)) {
      try {
        toJSON = value.toJSON;
      } catch (_err) {
        toJSON = null;
      }
    }
    if (typeof toJSON === 'function') {
      let converted;
      try {
        converted = toJSON.call(value);
      } catch (_err) {
        return undefined;
      }
      if (converted !== value) {
        return sanitizeJsonValue(converted, visited, level + 1);
      }
    }
    if (Array.isArray(value)) {
      const out = [];
      for (let index = 0; index < value.length; index++) {
        let item;
        try {
          item = value[index];
        } catch (_err) {
          out.push(null);
          continue;
        }
        const safe = sanitizeJsonValue(item, visited, level + 1);
        out.push(safe === undefined ? null : safe);
      }
      return out;
    }
    const out = {};
    for (const key of Object.keys(value)) {
      if (isUnsafeKey(key)) continue;
      let item;
      try {
        item = value[key];
      } catch (_err) {
        continue;
      }
      const safe = sanitizeJsonValue(item, visited, level + 1);
      if (safe === undefined) continue;
      defineSafeKey(out, key, safe);
    }
    return out;
  } finally {
    visited.delete(value);
  }
}

function safeJson(value) {
  const safe = sanitizeJsonValue(value, new Set(), 0);
  return safe === undefined ? undefined : safe;
}

function sanitizeSettingsObject(settings) {
  const out = {};
  if (!settings || typeof settings !== 'object' || Array.isArray(settings)) return out;
  for (const key of Object.keys(settings)) {
    if (!key || isUnsafeKey(key)) continue;
    let value;
    try {
      value = settings[key];
    } catch (_err) {
      continue;
    }
    const safe = sanitizeJsonValue(value, new Set(), 0);
    if (safe === undefined) continue;
    defineSafeKey(out, key, safe);
  }
  return out;
}

function cloneSettings(settings) {
  return sanitizeSettingsObject(settings);
}

function lookupSettingKeyPath(settings, parts, start) {
  if (!settings || typeof settings !== 'object') {
    return { found: false, value: undefined };
  }
  for (let take = parts.length - start; take >= 1; take--) {
    const key = parts.slice(start, start + take).join('.');
    if (!Object.prototype.hasOwnProperty.call(settings, key)) continue;
    const value = settings[key];
    if (start + take === parts.length) return { found: true, value };
    const nested = lookupSettingKeyPath(value, parts, start + take);
    if (nested.found) return nested;
  }
  return { found: false, value: undefined };
}

function lookupSettingKey(settings, key) {
  if (!settings || typeof settings !== 'object') return { found: false, value: undefined };
  const text = String(key);
  if (!text || isUnsafeKey(text)) return { found: false, value: undefined };
  if (Object.prototype.hasOwnProperty.call(settings, text)) {
    return { found: true, value: settings[text] };
  }
  const parts = text.split('.');
  if (parts.length < 2) return { found: false, value: undefined };
  return lookupSettingKeyPath(settings, parts, 0);
}

// Bound recursive schema/settings traversal so giant or malicious configs
// cannot create unbounded enumeration or contextKey event storms.
const CONFIG_CONTEXT_MAX_KEY_DEPTH = 8;
const CONFIG_CONTEXT_MAX_DESCENDANT_KEYS = 1024;

function isLanguageOverrideKey(key) {
  return typeof key === 'string' && key.startsWith('[');
}

function collectNestedSettingContextKeys(keys, value, prefix, depth, budget) {
  if (!isPlainObject(value) || depth >= CONFIG_CONTEXT_MAX_KEY_DEPTH) return;
  for (const key of Object.keys(value)) {
    if (budget.remaining <= 0) return;
    if (typeof key !== 'string' || !key || isUnsafeKey(key)) continue;
    if (isLanguageOverrideKey(key)) continue;
    const path = `${prefix}.${key}`;
    if (!path || isUnsafeKey(path)) continue;
    budget.remaining -= 1;
    keys.add(path);
    const child = value[key];
    if (isPlainObject(child)) {
      collectNestedSettingContextKeys(keys, child, path, depth + 1, budget);
    }
  }
}

function schemaContextDefaultFromSchema(schema, depth, budget) {
  if (!isPlainObject(schema) || depth > CONFIG_CONTEXT_MAX_KEY_DEPTH) return undefined;
  if (budget.remaining <= 0) return undefined;
  budget.remaining -= 1;
  if (Object.prototype.hasOwnProperty.call(schema, 'default')) {
    const value = cloneJsonValue(schema.default);
    if (value !== undefined) return value;
  }
  const properties = schema.properties;
  if (!isPlainObject(properties)) return undefined;
  const out = {};
  let found = false;
  for (const key of Object.keys(properties)) {
    if (budget.remaining <= 0) break;
    if (!key || isUnsafeKey(key) || isLanguageOverrideKey(key)) continue;
    const child = schemaContextDefaultFromSchema(properties[key], depth + 1, budget);
    if (child === undefined) continue;
    defineSafeKey(out, key, child);
    found = true;
  }
  return found ? out : undefined;
}

function publishConfigContextKeys() {
  if (!state.initialized) return;
  ensureConfigContributions();
  const keys = new Set([
    ...Object.keys(state.configDefaults || {}),
    ...Object.keys(state.configMeta || {}),
  ]);
  const settings =
    state.settings && typeof state.settings === 'object' ? state.settings : {};
  const nestedBudget = { remaining: CONFIG_CONTEXT_MAX_DESCENDANT_KEYS };
  for (const key of Object.keys(settings)) {
    if (typeof key !== 'string' || !key || isUnsafeKey(key)) continue;
    keys.add(key);
    if (isLanguageOverrideKey(key)) continue;
    const value = settings[key];
    if (isPlainObject(value)) {
      const depth = key.split('.').length;
      if (depth < CONFIG_CONTEXT_MAX_KEY_DEPTH) {
        collectNestedSettingContextKeys(keys, value, key, depth, nestedBudget);
      }
    }
  }
  const published = state.publishedConfigKeys;
  // Keep previously published keys in the candidate set so removing an
  // uncontributed top-level or nested setting emits its `false` event.
  for (const fullKey of Object.keys(published)) {
    if (!fullKey.startsWith('config.')) continue;
    const key = fullKey.slice('config.'.length);
    if (key && !isUnsafeKey(key)) keys.add(key);
  }
  const schemaDefaultBudget = { remaining: CONFIG_CONTEXT_MAX_DESCENDANT_KEYS };
  for (const key of keys) {
    if (!key || isUnsafeKey(key)) continue;
    let found = lookupSettingKey(settings, key);
    if (!found.found) found = lookupSettingKey(state.configDefaults, key);
    if (!found.found) {
      const meta = Object.prototype.hasOwnProperty.call(state.configMeta, key)
        ? state.configMeta[key]
        : null;
      if (meta && isPlainObject(meta)) {
        const schemaDefault = schemaContextDefaultFromSchema(meta, 0, schemaDefaultBudget);
        if (schemaDefault !== undefined) found = { found: true, value: schemaDefault };
      }
    }
    const fullKey = `config.${key}`;
    if (!found.found || found.value === undefined) {
      if (Object.prototype.hasOwnProperty.call(published, fullKey)) {
        delete published[fullKey];
        defineSafeKey(state.contextKeys, fullKey, false);
        send({ type: 'contextKey', key: fullKey, value: false });
      }
      continue;
    }
    const safe = sanitizeJsonValue(found.value, new Set(), 0);
    if (safe === undefined) continue;
    if (
      Object.prototype.hasOwnProperty.call(published, fullKey) &&
      jsonValuesEqual(published[fullKey], safe)
    ) {
      continue;
    }
    defineSafeKey(published, fullKey, safe);
    defineSafeKey(state.contextKeys, fullKey, safe);
    send({ type: 'contextKey', key: fullKey, value: safe });
  }
}

function jsonValuesEqual(a, b) {
  if (a === b) return true;
  if (a === null || b === null) return false;
  if (typeof a !== typeof b) return false;
  if (typeof a !== 'object') return false;
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  if (Array.isArray(a)) {
    if (a.length !== b.length) return false;
    for (let index = 0; index < a.length; index++) {
      if (!jsonValuesEqual(a[index], b[index])) return false;
    }
    return true;
  }
  const keysA = Object.keys(a);
  const keysB = Object.keys(b);
  if (keysA.length !== keysB.length) return false;
  for (const key of keysA) {
    if (!Object.prototype.hasOwnProperty.call(b, key)) return false;
    if (!jsonValuesEqual(a[key], b[key])) return false;
  }
  return true;
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function collectChangedSettingKeys(previous, next) {
  const changed = [];
  const walk = (left, right, prefix) => {
    if (jsonValuesEqual(left, right)) return;
    if (isPlainObject(left) && isPlainObject(right)) {
      const keys = new Set([...Object.keys(left), ...Object.keys(right)]);
      for (const key of keys) {
        if (isUnsafeKey(key)) continue;
        const path = prefix ? `${prefix}.${key}` : key;
        walk(left[key], right[key], path);
      }
      return;
    }
    if (prefix) changed.push(prefix);
  };
  walk(previous || {}, next || {}, '');
  return changed;
}

function applySettingValue(settings, key, value, isRemove) {
  if (!settings || typeof settings !== 'object') return false;
  if (!key || isUnsafeKey(key)) return false;
  deleteSettingKey(settings, key);
  if (isRemove) return true;
  const safe = sanitizeJsonValue(value, new Set(), 0);
  if (safe === undefined) return false;
  return defineSafeKey(settings, key, safe);
}

function effectiveSettingsWithPending() {
  const effective = cloneSettings(state.confirmedSettings);
  const pending = Array.from(state.pendingSettingUpdates.values()).sort(
    (a, b) => a.sequence - b.sequence
  );
  for (const update of pending) {
    applySettingValue(effective, update.key, update.value, update.isRemove);
  }
  return effective;
}

function dispatchConfigurationChangedSafe(changedKeys) {
  try {
    if (bridge && bridge.dispatch && typeof bridge.dispatch.configurationChanged === 'function') {
      bridge.dispatch.configurationChanged(Array.isArray(changedKeys) ? changedKeys : []);
    }
  } catch (err) {
    log(`configuration change dispatch failed: ${describeError(err)}`);
  }
}

function reconcileEffectiveSettings() {
  const next = effectiveSettingsWithPending();
  const changedKeys = collectChangedSettingKeys(state.settings, next);
  state.settings = next;
  publishConfigContextKeys();
  if (changedKeys.length > 0) dispatchConfigurationChangedSafe(changedKeys);
  return changedKeys.length > 0;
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
            ? item.command.arguments.map((arg) =>
                arg === child
                  ? { $bucodeTreeItem: true, viewId, handle }
                  : safeJson(arg) === undefined
                    ? null
                    : safeJson(arg)
              )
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
  for (const key of ['file', 'line', 'column', 'endLine', 'endColumn', 'severity', 'message']) {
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
    ensureProblemContributions();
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
      if (!uri || isUnsafeKey(uri)) continue;
      let range;
      if (entry.range) range = entry.range;
      else if (entry.start && entry.end) range = { start: entry.start, end: entry.end };
      if (!range) continue;
      if (!Object.prototype.hasOwnProperty.call(changes, uri)) {
        if (!defineSafeKey(changes, uri, [])) continue;
      }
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
    case 'declaration':
    case 'typeDefinition':
    case 'implementation':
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
    case 'declaration':
      return provider.provideDeclaration ? provider.provideDeclaration(document, position, token) : undefined;
    case 'typeDefinition':
      return provider.provideTypeDefinition ? provider.provideTypeDefinition(document, position, token) : undefined;
    case 'implementation':
      return provider.provideImplementation ? provider.provideImplementation(document, position, token) : undefined;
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
  // Startup extensions can contribute language providers from their eager
  // activation. Keep language requests deterministic while that still runs.
  if (state.startupActivation) await state.startupActivation;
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
    let providerIndex = 0;
    for (const reg of state.languageProviders.values()) {
      const index = providerIndex++;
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
      if (score > 0) providers.push({ reg, score, index });
    }
    if (providers.length === 0) {
      sendResponse({ matched: false, ok: true, result: null });
      return;
    }
    providers.sort((a, b) => b.score - a.score || a.index - b.index);
    const sortedProviders = providers.map((entry) => entry.reg);
    const position = new vscode.Position(Math.max(0, Number(msg.line) || 0), Math.max(0, Number(msg.character) || 0));
    const endLine = typeof msg.endLine === 'number' ? msg.endLine : position.line;
    const endCharacter = typeof msg.endCharacter === 'number' ? msg.endCharacter : position.character;
    const range = new vscode.Range(position.line, position.character, endLine, endCharacter);
    const results = [];
    const errors = [];
    for (const reg of sortedProviders) {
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
    if (errors.length > 0 && errors.length === sortedProviders.length) {
      sendResponse({ matched: true, ok: false, error: errors[0] });
      return;
    }
    const normalized = normalizeLanguageResult(kind, results);
    if (
      normalized &&
      typeof normalized === 'object' &&
      (kind === 'semanticTokens' ||
        kind === 'documentSemanticTokens' ||
        kind === 'documentRangeSemanticTokens')
    ) {
      for (const reg of sortedProviders) {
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

let languageContributionIndex = null;
let contributedLanguageIdListCache = null;
let extensionByIdCache = null;

function invalidateExtensionCaches() {
  languageContributionIndex = null;
  contributedLanguageIdListCache = null;
  extensionByIdCache = null;
}

function extensionIndex() {
  if (!extensionByIdCache) {
    extensionByIdCache = new Map();
    for (const extension of state.extensions) {
      const id = String(extension.id || '').toLowerCase();
      if (!extensionByIdCache.has(id)) extensionByIdCache.set(id, extension);
    }
  }
  return extensionByIdCache;
}

function buildLanguageContributionIndex() {
  const filenameMatches = new Map();
  const extensionMatches = new Map();
  const patternMatches = [];
  for (const extension of state.extensions) {
    if (!extension.enabled) continue;
    const languages = Array.isArray(extension.languages) ? extension.languages : [];
    for (const language of languages) {
      if (!language || typeof language.id !== 'string' || !language.id) continue;
      for (const filename of language.filenames || []) {
        filenameMatches.set(String(filename).toLowerCase(), language.id);
      }
      for (const raw of language.extensions || []) {
        const normalized = String(raw).trim().replace(/^\./, '').toLowerCase();
        if (normalized) extensionMatches.set(normalized, language.id);
      }
      for (const pattern of language.filenamePatterns || []) {
        try {
          patternMatches.push({ re: globToRegExp(pattern), id: language.id });
        } catch (_err) {
          // Ignore malformed patterns.
        }
      }
    }
  }
  return { filenameMatches, extensionMatches, patternMatches };
}

function contributedLanguageIdForPath(pathValue) {
  const full = String(pathValue === undefined || pathValue === null ? '' : pathValue);
  if (!full) return undefined;
  const base = nodePath.basename(full);
  const lowerBase = base.toLowerCase();
  const ext = nodePath.extname(full).slice(1).toLowerCase();
  const index =
    languageContributionIndex || (languageContributionIndex = buildLanguageContributionIndex());
  const filenameMatch = index.filenameMatches.get(lowerBase);
  const extensionMatch = ext ? index.extensionMatches.get(ext) : undefined;
  if (filenameMatch || extensionMatch) return filenameMatch || extensionMatch;
  let patternMatch;
  for (const entry of index.patternMatches) {
    if (entry.re.test(base) || entry.re.test(full)) patternMatch = entry.id;
  }
  return patternMatch;
}

function contributedLanguageIds() {
  if (!contributedLanguageIdListCache) {
    const ids = [];
    const seen = new Set();
    for (const extension of state.extensions) {
      if (!extension.enabled) continue;
      for (const language of extension.languages || []) {
        if (language && typeof language.id === 'string' && language.id && !seen.has(language.id)) {
          seen.add(language.id);
          ids.push(language.id);
        }
      }
    }
    contributedLanguageIdListCache = ids;
  }
  return contributedLanguageIdListCache.slice();
}

function extensionMetadata(ext) {
  return {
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
    exports: ext.api,
    icons: ext.icons,
  };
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
    ensureConfigContributions();
    return state.configDefaults;
  },
  getSettingDefault(key) {
    const k = String(key);
    if (!k || isUnsafeKey(k)) return { found: false };
    ensureConfigContributions();
    return Object.prototype.hasOwnProperty.call(state.configDefaults, k)
      ? { found: true, value: state.configDefaults[k] }
      : { found: false };
  },
  getSettingSchema(key) {
    const k = String(key);
    if (!k || isUnsafeKey(k)) return null;
    ensureConfigContributions();
    return Object.prototype.hasOwnProperty.call(state.configMeta, k) ? state.configMeta[k] : null;
  },
  getLanguageSettingDefaults(languageId) {
    const lang = String(languageId);
    if (!lang || isUnsafeKey(lang)) return {};
    ensureConfigContributions();
    return Object.prototype.hasOwnProperty.call(state.languageConfigDefaults, lang)
      ? state.languageConfigDefaults[lang]
      : {};
  },
  getLanguageSettingDefault(languageId, key) {
    const lang = String(languageId);
    const k = String(key);
    if (!lang || !k || isUnsafeKey(lang) || isUnsafeKey(k)) return { found: false };
    ensureConfigContributions();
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
      appRoot: APP_ROOT,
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
    if (!name || isUnsafeKey(name)) return false;
    const safe = sanitizeJsonValue(value, new Set(), 0);
    const stored = safe === undefined ? null : safe;
    defineSafeKey(state.contextKeys, name, stored);
    send({ type: 'contextKey', key: name, value: stored });
    return true;
  },
  getActiveSnapshot,
  getDocument: getDocumentSnapshot,
  getDocuments() {
    return Array.from(state.documents.values()).map(snapshotOf);
  },
  getExtensions() {
    return state.extensions.map(extensionMetadata);
  },
  getExtension(extensionId) {
    if (extensionId === undefined || extensionId === null) return null;
    const ext = findExtensionById(String(extensionId));
    return ext ? extensionMetadata(ext) : null;
  },
  isExtensionActive(extensionId) {
    const id = String(extensionId).toLowerCase();
    const ext = extensionIndex().get(id);
    return Boolean(ext && ext.activated);
  },
  activateExtension(extensionId) {
    const id = String(extensionId).toLowerCase();
    const ext = extensionIndex().get(id);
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
    return pendingUiRequest(
      requestId,
      {
        type: 'notification',
        requestId,
        level: String(level),
        text: String(text),
        items: items.map((item) => String(item)),
      },
      undefined,
      undefined,
      true
    );
  },
  requestQuickPick(payload) {
    const requestId = state.nextId++;
    return pendingUiRequest(
      requestId,
      { ...payload, type: 'showQuickPick', requestId },
      undefined,
      undefined,
      true
    );
  },
  requestInputBox(payload) {
    const requestId = state.nextId++;
    return pendingUiRequest(
      requestId,
      { ...payload, type: 'showInputBox', requestId },
      undefined,
      undefined,
      true
    );
  },
  requestTask(executionId, task) {
    const requestId = state.nextId++;
    return new Promise((resolve) => {
      let settled = false;
      const finish = (result) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        state.pendingTasks.delete(requestId);
        resolve(result && typeof result === 'object' ? result : { ok: false, error: 'task failed' });
      };
      const timer = setTimeout(() => {
        finish({ ok: false, error: 'task start timed out' });
      }, 5000);
      if (timer && typeof timer.unref === 'function') timer.unref();
      const entry = {
        timer,
        resolve: finish,
        shutdownValue: { ok: false, error: 'extension host shutting down' },
      };
      state.pendingTasks.set(requestId, entry);
      if (!send({ type: 'executeTask', requestId, executionId: String(executionId), task })) {
        finish({ ok: false, error: 'failed to send task request' });
      }
    });
  },
  resolveProblemMatchers(names, cwd) {
    if (!Array.isArray(names) || names.length === 0) return [];
    ensureProblemContributions();
    const out = [];
    for (const rawEntry of names) {
      let raw = null;
      if (typeof rawEntry === 'string') {
        const key = rawEntry.replace(/^\$/, '').trim();
        if (!key || isUnsafeKey(key)) continue;
        raw = state.problemMatchers.get(key);
      } else if (rawEntry && typeof rawEntry === 'object' && !Array.isArray(rawEntry)) {
        raw = rawEntry;
        if (!raw.pattern) {
          const lookup =
            typeof raw.name === 'string' && raw.name
              ? raw.name
              : typeof raw.owner === 'string' && raw.owner
                ? raw.owner
                : '';
          if (lookup) {
            const key = lookup.replace(/^\$/, '').trim();
            const registered = key && !isUnsafeKey(key) ? state.problemMatchers.get(key) : null;
            if (registered && typeof registered === 'object') {
              raw = { ...registered, ...raw, pattern: registered.pattern };
            }
          }
        }
      }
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
    return new Promise((resolve, reject) => {
      if (hostShuttingDown || state.shuttingDown) {
        reject(new Error('extension host shutting down'));
        return;
      }
      if (typeof key !== 'string' || key.length === 0) {
        reject(new Error('setting key must be a non-empty string'));
        return;
      }
      if (isUnsafeKey(key)) {
        reject(new Error(`unsafe setting key '${key}'`));
        return;
      }
      let normalizedTarget;
      if (target !== undefined && target !== null) {
        if (target !== 1 && target !== 2 && target !== 3) {
          reject(new Error('invalid configuration target'));
          return;
        }
        normalizedTarget = target;
      }
      const isRemove = value === undefined || value === null;
      let safeValue;
      if (!isRemove) {
        safeValue = sanitizeJsonValue(value, new Set(), 0);
        if (safeValue === undefined) {
          reject(new Error('setting value is not JSON-serializable'));
          return;
        }
      }
      const requestId = state.nextId++;
      let settled = false;
      const entry = {
        requestId,
        sequence: requestId,
        key,
        value: isRemove ? undefined : safeValue,
        isRemove,
        target: normalizedTarget,
        timer: null,
        resolve() {
          if (settled) return;
          settled = true;
          clearTimeout(entry.timer);
          entry.timer = null;
          if (state.pendingSettingUpdates.get(requestId) === entry) {
            state.pendingSettingUpdates.delete(requestId);
          }
          reconcileEffectiveSettings();
          resolve();
        },
        reject(error) {
          if (settled) return;
          settled = true;
          clearTimeout(entry.timer);
          entry.timer = null;
          if (state.pendingSettingUpdates.get(requestId) === entry) {
            state.pendingSettingUpdates.delete(requestId);
          }
          reconcileEffectiveSettings();
          reject(error instanceof Error ? error : new Error(String(error)));
        },
      };
      state.pendingSettingUpdates.set(requestId, entry);
      // Apply optimistically so getConfiguration() observes the value while
      // the workbench persists it and sends back a refreshed snapshot.
      reconcileEffectiveSettings();
      entry.timer = setTimeout(() => {
        entry.reject(new Error(`setting update '${key}' timed out`));
      }, 800);
      if (entry.timer && typeof entry.timer.unref === 'function') entry.timer.unref();
      const event = {
        type: 'settingUpdate',
        requestId,
        key,
        value: isRemove ? null : safeValue,
      };
      if (normalizedTarget !== undefined) event.target = normalizedTarget;
      if (!send(event)) {
        entry.reject(new Error('failed to send setting update'));
      }
    });
  },
  uiRequest(kind, payload, token) {
    const requestId = state.nextId++;
    const extra = payload && typeof payload === 'object' && !Array.isArray(payload) ? payload : {};
    return pendingUiRequest(
      requestId,
      { ...extra, type: 'uiRequest', requestId, kind: String(kind) },
      token,
      null,
      false
    );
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
    if (typeof opts.viewType === 'string') {
      const viewType = opts.viewType.trim().slice(0, 256);
      if (viewType) event.viewType = viewType;
    }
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
    const id = String(command);
    const ownerExt = extensionOwner.getStore();
    if (ownerExt && (ownerExt.failed || ownerExt.disabled)) {
      return;
    }
    const owner =
      ownerExt && typeof ownerExt.id === 'string' && ownerExt.id ? ownerExt.id : undefined;
    const existing = state.commands.get(id);
    let previous = existing || null;
    if (existing && existing.owner === owner) {
      previous = existing.previous || null;
    }
    state.commands.set(id, { handler, token, owner, previous });
    state.failedCommands.delete(id);
  },
  unregisterCommand(command, token) {
    const id = String(command);
    const entry = state.commands.get(id);
    if (!entry) return;
    const matchesToken = (candidate) => !token || candidate.token === token;
    if (matchesToken(entry)) {
      if (entry.previous) state.commands.set(id, entry.previous);
      else state.commands.delete(id);
      return;
    }
    let prev = entry;
    let cursor = entry.previous;
    while (cursor) {
      if (matchesToken(cursor)) {
        prev.previous = cursor.previous || null;
        return;
      }
      prev = cursor;
      cursor = cursor.previous;
    }
  },
  async executeCommand(command, args) {
    const builtin = runBuiltinCommand(command, args);
    if (builtin) return builtin.result;
    const entry = await resolveCommand(String(command));
    return await entry.handler(...(Array.isArray(args) ? args : []));
  },
  getCommands() {
    return Array.from(state.commands.keys());
  },
  requestEdit(requestId, pathValue, edits) {
    return requestEditWithAck(requestId, {
      type: 'applyEdits',
      requestId,
      path: String(pathValue),
      edits,
    });
  },
  requestSnippet(requestId, pathValue, snippet) {
    return requestEditWithAck(requestId, {
      type: 'applySnippet',
      requestId,
      path: String(pathValue),
      snippet: String(snippet),
    });
  },
  startDebugging(requestId, target, folder) {
    return debugRequest(requestId, 'startDebugging', () => {
      const msg = { type: 'startDebugging', requestId };
      if (typeof target === 'string') msg.name = target;
      else if (target && typeof target === 'object') msg.configuration = target;
      if (folder !== undefined && folder !== null && folder !== '') msg.folder = String(folder);
      return send(msg);
    });
  },
  stopDebugging(requestId, sessionId) {
    return debugRequest(requestId, 'stopDebugging', () => {
      const msg = { type: 'stopDebugging', requestId };
      if (sessionId !== undefined && sessionId !== null && sessionId !== '') {
        msg.sessionId = String(sessionId);
      }
      return send(msg);
    });
  },
  addBreakpoints(requestId, breakpoints) {
    return debugRequest(requestId, 'addBreakpoints', () => {
      return send({
        type: 'addBreakpoints',
        requestId,
        breakpoints: Array.isArray(breakpoints) ? breakpoints : [],
      });
    });
  },
  removeBreakpoints(requestId, breakpoints) {
    return debugRequest(requestId, 'removeBreakpoints', () => {
      return send({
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
    return send({ type: 'webviewPostMessage', panelId: String(panelId), message });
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
    return send({ type: 'webviewViewPostMessage', viewId: String(viewId), message });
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

let vscode = null;
let vscodeLoadFailed = false;

function githubCopilotConfigPath() {
  const xdgConfigHome = process.env.XDG_CONFIG_HOME;
  if (xdgConfigHome && xdgConfigHome.trim()) {
    return nodePath.join(xdgConfigHome, 'github-copilot', 'apps.json');
  }
  return nodePath.join(os.homedir(), '.config', 'github-copilot', 'apps.json');
}

// Register a lazy, read-only GitHub authentication provider backed by the
// Copilot CLI's cached OAuth sessions. The file is only read on first
// authentication query so startup stays free of extra disk I/O.
function ensureGithubAuthProvider() {
  if (!vscode || !vscode.authentication || typeof vscode.authentication.registerAuthenticationProvider !== 'function') {
    return;
  }
  if (globalThis.__bucodeGithubAuthProviderRegistered) return;
  globalThis.__bucodeGithubAuthProviderRegistered = true;
  const emitter = new vscode.EventEmitter();
  let cachedSession = null;
  const loadSession = () => {
    if (cachedSession) return cachedSession;
    let parsed;
    try {
      parsed = JSON.parse(fs.readFileSync(githubCopilotConfigPath(), 'utf8'));
    } catch (_err) {
      return null;
    }
    if (!parsed || typeof parsed !== 'object') return null;
    const entries = Object.entries(parsed);
    let entry = entries.find(([key]) => key === 'github.com:Iv1.b507a08c87ecfe98');
    if (!entry) entry = entries.find(([key]) => key.startsWith('github.com:Iv1.b507a08c87ecfe98'));
    if (!entry) return null;
    const value = entry[1];
    if (!value || typeof value !== 'object') return null;
    const token = typeof value.oauth_token === 'string' ? value.oauth_token : '';
    if (!token) return null;
    const login = typeof value.user === 'string' && value.user ? value.user : 'github';
    const scopes = Array.isArray(value.scopes)
      ? value.scopes.filter((scope) => typeof scope === 'string' && scope)
      : [];
    cachedSession = {
      id: `copilot:${login}`,
      accessToken: token,
      account: { id: login, label: login },
      scopes,
    };
    return cachedSession;
  };
  const provider = {
    onDidChangeSessions: emitter.event,
    getSessions(_scopes, _options) {
      const session = loadSession();
      return Promise.resolve(session ? [session] : []);
    },
    createSession(_scopes, _options) {
      const session = loadSession();
      return Promise.resolve(session || undefined);
    },
    removeSession(_sessionId) {
      const removed = cachedSession;
      cachedSession = null;
      if (removed) {
        try {
          emitter.fire({ removed: [removed.id] });
        } catch (_err) {
          // ignore listener failures
        }
      }
      return Promise.resolve();
    },
    dispose() {
      cachedSession = null;
      try {
        emitter.dispose();
      } catch (_err) {
        // ignore
      }
    },
  };
  try {
    vscode.authentication.registerAuthenticationProvider('github', 'GitHub', provider, {
      supportsMultipleAccounts: false,
    });
  } catch (err) {
    try {
      send({ type: 'log', message: `failed to register github authentication provider: ${describeError(err)}` });
    } catch (_err) {
      // ignore
    }
  }
}

// Extensions and host-side API bridges need the shim only when something
// actually activates or dispatches. Load it on demand and replay the latest
// theme/log level state that init or later messages stored.
function ensureVscode() {
  if (vscode) return vscode;
  if (vscodeLoadFailed) return null;
  try {
    vscode = require(SHIM_PATH);
  } catch (err) {
    vscodeLoadFailed = true;
    send({ type: 'log', message: `failed to load vscode shim: ${err && err.stack ? err.stack : err}` });
    process.exit(1);
    return null;
  }
  if (
    state.themeKind &&
    bridge.dispatch &&
    typeof bridge.dispatch.themeChanged === 'function'
  ) {
    bridge.dispatch.themeChanged(state.themeKind);
  }
  if (bridge.dispatch && typeof bridge.dispatch.logLevelChanged === 'function') {
    bridge.dispatch.logLevelChanged(state.envLogLevel);
  }
  ensureGithubAuthProvider();
  return vscode;
}

// ---------------------------------------------------------------------------
// Discovery and activation
// ---------------------------------------------------------------------------

// Standard VS Code extension folders are named
// `<publisher>.<name>-<semver>[-<targetPlatform>]`. Recognizing the shape lets
// discovery skip obsolete versions before reading/parsing their manifests.
const EXTENSION_FOLDER_RE =
  /^(.+)-(\d+\.\d+\.\d+(?:-(?!(?:linux|alpine|darwin|win32|web|freebsd|openbsd|sunos)(?:-[A-Za-z0-9]+)*$)[0-9A-Za-z]+(?:\.[0-9A-Za-z]+)*)?)(?:-((?:linux|alpine|darwin|win32|web|freebsd|openbsd|sunos)(?:-[A-Za-z0-9]+)*))?$/;

function parseExtensionFolderName(name) {
  const match = EXTENSION_FOLDER_RE.exec(name);
  if (!match) return null;
  return { folderId: match[1], version: match[2] };
}

function parseVersionForCompare(version) {
  const text = String(version === undefined || version === null ? '' : version).trim();
  let core = text;
  const plus = core.indexOf('+');
  if (plus >= 0) core = core.slice(0, plus);
  const dash = core.indexOf('-');
  const prerelease = dash >= 0 ? core.slice(dash + 1) : '';
  if (dash >= 0) core = core.slice(0, dash);
  const numbers = core.split('.');
  let major = 0;
  let minor = 0;
  let patch = 0;
  if (numbers.length > 0) major = parseInt(numbers[0], 10) || 0;
  if (numbers.length > 1) minor = parseInt(numbers[1], 10) || 0;
  if (numbers.length > 2) patch = parseInt(numbers[2], 10) || 0;
  return { major, minor, patch, prerelease: prerelease ? prerelease.split('.') : null };
}

function compareVersions(a, b) {
  const left = parseVersionForCompare(a);
  const right = parseVersionForCompare(b);
  if (left.major !== right.major) return left.major < right.major ? -1 : 1;
  if (left.minor !== right.minor) return left.minor < right.minor ? -1 : 1;
  if (left.patch !== right.patch) return left.patch < right.patch ? -1 : 1;
  if (!left.prerelease && !right.prerelease) return 0;
  if (!left.prerelease) return 1;
  if (!right.prerelease) return -1;
  const length = Math.max(left.prerelease.length, right.prerelease.length);
  for (let i = 0; i < length; i++) {
    const l = left.prerelease[i];
    const r = right.prerelease[i];
    if (l === undefined) return -1;
    if (r === undefined) return 1;
    if (l === r) continue;
    const ln = /^\d+$/.test(l);
    const rn = /^\d+$/.test(r);
    if (ln && rn) {
      const lv = parseInt(l, 10);
      const rv = parseInt(r, 10);
      if (lv !== rv) return lv < rv ? -1 : 1;
      continue;
    }
    if (ln !== rn) return ln ? -1 : 1;
    return l < r ? -1 : 1;
  }
  return 0;
}

function manifestIdentity(manifest, fallbackName) {
  const name =
    typeof manifest.name === 'string' && manifest.name ? manifest.name : fallbackName;
  const publisher = typeof manifest.publisher === 'string' ? manifest.publisher : '';
  return { name, publisher, id: publisher ? `${publisher}.${name}` : name };
}

function readManifestFile(extensionDir) {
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
  return { manifest, raw };
}

function localizeManifest(manifest, extensionDir, raw) {
  // Nearly all manifests have no `%key%` placeholders. Avoid probing/reading
  // package.nls.json unless the raw JSON can contain one.
  if (
    !raw ||
    !(raw.includes('"%') || raw.includes('\\u0025'))
  ) {
    return;
  }
  // VS Code packages localize labels through package.nls.json (`%key%`).
  try {
    const nlsPath = nodePath.join(extensionDir, 'package.nls.json');
    const nlsRaw = fs.readFileSync(nlsPath, 'utf8').replace(/^\uFEFF/, '');
    const nls = JSON.parse(nlsRaw);
    if (nls && typeof nls === 'object') {
      const localize = (value) => {
        if (typeof value !== 'string') return value;
        const match = /^%(.+)%$/.exec(value);
        return match && typeof nls[match[1]] === 'string' ? nls[match[1]] : value;
      };
      if (manifest.contributes) {
        for (const list of ['commands', 'themes', 'iconThemes', 'submenus']) {
          if (Array.isArray(manifest.contributes[list])) {
            for (const item of manifest.contributes[list]) {
              if (item && typeof item.label === 'string') item.label = localize(item.label);
              if (item && typeof item.title === 'string') item.title = localize(item.title);
              if (item && typeof item.category === 'string') item.category = localize(item.category);
              if (item && typeof item.shortTitle === 'string') item.shortTitle = localize(item.shortTitle);
              if (item && typeof item.description === 'string') item.description = localize(item.description);
            }
          }
        }
        if (Array.isArray(manifest.contributes.viewsWelcome)) {
          for (const item of manifest.contributes.viewsWelcome) {
            if (item && typeof item.contents === 'string') item.contents = localize(item.contents);
          }
        }
        if (Array.isArray(manifest.contributes.customEditors)) {
          for (const item of manifest.contributes.customEditors) {
            if (item && typeof item.displayName === 'string') item.displayName = localize(item.displayName);
          }
        }
        const rawViewContainers = manifest.contributes.viewsContainers;
        if (rawViewContainers && typeof rawViewContainers === 'object') {
          for (const list of Object.values(rawViewContainers)) {
            if (!Array.isArray(list)) continue;
            for (const item of list) {
              if (item && typeof item.title === 'string') item.title = localize(item.title);
            }
          }
        }
        const rawViewsByContainer = manifest.contributes.views;
        if (rawViewsByContainer && typeof rawViewsByContainer === 'object' && !Array.isArray(rawViewsByContainer)) {
          for (const list of Object.values(rawViewsByContainer)) {
            if (!Array.isArray(list)) continue;
            for (const item of list) {
              if (item && typeof item.name === 'string') item.name = localize(item.name);
              if (item && typeof item.contextualTitle === 'string') {
                item.contextualTitle = localize(item.contextualTitle);
              }
              if (item && typeof item.accessibilityHelpContent === 'string') {
                item.accessibilityHelpContent = localize(item.accessibilityHelpContent);
              }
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
  } catch (_err) {
    // Localization is best-effort; raw labels still work.
  }
}

function resolveExtensionGroup(group) {
  let fallback = null;
  while (group.next < group.tryOrder.length) {
    const candidate = group.tryOrder[group.next++];
    const parsed = readManifestFile(candidate.extensionDir);
    if (!parsed) continue;
    const identity = manifestIdentity(parsed.manifest, candidate.entryName);
    const record = {
      ...candidate,
      manifest: parsed.manifest,
      raw: parsed.raw,
      name: identity.name,
      publisher: identity.publisher,
      id: identity.id,
      version:
        typeof parsed.manifest.version === 'string' ? parsed.manifest.version : '0.0.0',
    };
    if (!fallback) fallback = record;
    if (
      identity.id.toLowerCase() === group.folderId.toLowerCase() &&
      parsed.manifest.version === candidate.version
    ) {
      return record;
    }
  }
  return fallback;
}

function deleteSettingKey(settings, key) {
  if (!settings || typeof settings !== 'object' || Array.isArray(settings)) return false;
  const text = String(key === undefined || key === null ? '' : key);
  if (!text || isUnsafeKey(text)) return false;
  let deleted = false;
  if (Object.prototype.hasOwnProperty.call(settings, text)) {
    delete settings[text];
    deleted = true;
  }
  const parts = text.split('.');
  if (parts.length < 2) return deleted;
  let current = settings;
  for (let i = 0; i < parts.length - 1; i++) {
    if (
      !current ||
      typeof current !== 'object' ||
      !Object.prototype.hasOwnProperty.call(current, parts[i])
    ) {
      return deleted;
    }
    current = current[parts[i]];
  }
  if (
    current &&
    typeof current === 'object' &&
    Object.prototype.hasOwnProperty.call(current, parts[parts.length - 1])
  ) {
    delete current[parts[parts.length - 1]];
    deleted = true;
  }
  return deleted;
}

function cloneJsonValue(value) {
  if (value === undefined) return undefined;
  const safe = sanitizeJsonValue(value, new Set(), 0);
  return safe === undefined ? undefined : safe;
}

function recordConfigurationSchemaProperty(key, safeSchema, extensionId, depth, budget) {
  if (!key || isUnsafeKey(key) || !isPlainObject(safeSchema)) return;
  if (depth > CONFIG_CONTEXT_MAX_KEY_DEPTH) return;
  if (!Object.prototype.hasOwnProperty.call(state.configMeta, key)) {
    defineSafeKey(state.configMeta, key, { ...safeSchema, id: key, extension: extensionId });
  }
  if (Object.prototype.hasOwnProperty.call(safeSchema, 'default')) {
    const alreadyDefined =
      Object.prototype.hasOwnProperty.call(state.configDefaults, key) ||
      (depth > 1 && lookupSettingKey(state.configDefaults, key).found);
    if (!alreadyDefined) {
      const defaultValue = cloneJsonValue(safeSchema.default);
      if (defaultValue !== undefined) defineSafeKey(state.configDefaults, key, defaultValue);
    }
  }
  if (depth >= CONFIG_CONTEXT_MAX_KEY_DEPTH) return;
  const properties = safeSchema.properties;
  if (!isPlainObject(properties)) return;
  for (const childKey of Object.keys(properties)) {
    if (budget.remaining <= 0) break;
    if (!childKey || isUnsafeKey(childKey) || isLanguageOverrideKey(childKey)) continue;
    const childSchema = properties[childKey];
    if (!isPlainObject(childSchema)) continue;
    const childPath = `${key}.${childKey}`;
    if (!childPath || isUnsafeKey(childPath)) continue;
    budget.remaining -= 1;
    recordConfigurationSchemaProperty(
      childPath,
      childSchema,
      extensionId,
      depth + 1,
      budget
    );
  }
}

function recordConfigurationContributions(manifest, extensionId, budget) {
  if (!manifest || !manifest.contributes || typeof manifest.contributes !== 'object') return;
  const schemaBudget =
    budget && typeof budget === 'object'
      ? budget
      : { remaining: CONFIG_CONTEXT_MAX_DESCENDANT_KEYS };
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
    for (const key of Object.keys(properties)) {
      if (!key || isUnsafeKey(key)) continue;
      const schema = properties[key];
      if (!schema || typeof schema !== 'object' || Array.isArray(schema)) continue;
      const safeSchema = sanitizeJsonValue(schema, new Set(), 0);
      if (!safeSchema || typeof safeSchema !== 'object' || Array.isArray(safeSchema)) continue;
      recordConfigurationSchemaProperty(key, safeSchema, extensionId, 1, schemaBudget);
    }
  }
  const rawDefaults = manifest.contributes.configurationDefaults;
  if (rawDefaults && typeof rawDefaults === 'object' && !Array.isArray(rawDefaults)) {
    for (const languageId of Object.keys(rawDefaults)) {
      if (!languageId || isUnsafeKey(languageId)) continue;
      const defaults = rawDefaults[languageId];
      if (!defaults || typeof defaults !== 'object' || Array.isArray(defaults)) continue;
      for (const key of Object.keys(defaults)) {
        if (!key || isUnsafeKey(key)) continue;
        const meta = state.configMeta[key];
        if (meta && typeof meta.scope === 'string' && meta.scope !== 'language-overridable') continue;
        let languageDefaults = state.languageConfigDefaults[languageId];
        if (!languageDefaults || typeof languageDefaults !== 'object') {
          languageDefaults = {};
          defineSafeKey(state.languageConfigDefaults, languageId, languageDefaults);
        }
        if (!Object.prototype.hasOwnProperty.call(languageDefaults, key)) {
          const safeValue = cloneJsonValue(defaults[key]);
          if (safeValue !== undefined) defineSafeKey(languageDefaults, key, safeValue);
        }
      }
    }
  }
}

let configContributionsBuilt = false;
let problemContributionsBuilt = false;

function ensureConfigContributions() {
  if (configContributionsBuilt) return;
  configContributionsBuilt = true;
  const schemaBudget = { remaining: CONFIG_CONTEXT_MAX_DESCENDANT_KEYS };
  for (const ext of state.extensions) {
    if (!ext || !ext.enabled || !ext.manifest) continue;
    recordConfigurationContributions(ext.manifest, ext.id, schemaBudget);
  }
}

function ensureProblemContributions() {
  if (problemContributionsBuilt) return;
  problemContributionsBuilt = true;
  for (const ext of state.extensions) {
    if (!ext || !ext.enabled || !ext.manifest) continue;
    const contributes = ext.manifest.contributes;
    if (!contributes || typeof contributes !== 'object') continue;
    const rawPatterns = Array.isArray(contributes.problemPatterns)
      ? contributes.problemPatterns
      : [];
    for (const item of rawPatterns) {
      if (!item || typeof item !== 'object' || typeof item.name !== 'string') continue;
      const key = item.name.replace(/^\$/, '').trim();
      if (!key || isUnsafeKey(key)) continue;
      const safeItem = sanitizeJsonValue(item, new Set(), 0);
      if (safeItem && typeof safeItem === 'object' && !Array.isArray(safeItem)) {
        state.problemPatterns.set(key, safeItem);
      }
    }
    const rawMatchers = Array.isArray(contributes.problemMatchers)
      ? contributes.problemMatchers
      : [];
    for (const item of rawMatchers) {
      if (typeof item === 'string') {
        const key = item.replace(/^\$/, '').trim();
        if (key && !isUnsafeKey(key)) state.problemMatchers.set(key, { name: item });
        continue;
      }
      if (!item || typeof item !== 'object' || typeof item.name !== 'string') continue;
      const key = item.name.replace(/^\$/, '').trim();
      if (!key || isUnsafeKey(key)) continue;
      const safeItem = sanitizeJsonValue(item, new Set(), 0);
      if (safeItem && typeof safeItem === 'object' && !Array.isArray(safeItem)) {
        state.problemMatchers.set(key, safeItem);
      }
    }
  }
}

// The integrated workbench only renders these menu locations; consumers with
// workbench=false (extension host API or tests) still receive every location.
const WORKBENCH_MENU_LOCATIONS = new Set([
  'commandPalette',
  'editor/context',
  'editor/title',
  'editor/title/context',
  'explorer/context',
  'view/title',
  'view/item/context',
  'scm/title',
  'scm/resourceState/context',
  'scm/resourceGroup/context',
  'scm/resourceFolder/context',
  'webview/context',
  'statusBar/remoteIndicator',
]);

function resolveCommandIcon(rawIcon, extensionDir) {
  let value = rawIcon;
  if (value && typeof value === 'object') {
    value =
      state.themeKind === 'light'
        ? value.light || value.dark
        : value.dark || value.light;
  }
  if (typeof value !== 'string' || !value.trim()) return undefined;
  const trimmed = value.trim();
  if (trimmed.startsWith('$(') || trimmed.startsWith('codicon-')) return trimmed;
  try {
    const resolved = nodePath.resolve(extensionDir, trimmed);
    if (fs.existsSync(resolved)) return resolved;
  } catch (_err) {
    // Fall through to the raw codicon-style name.
  }
  return trimmed;
}

function resolveContributionIcon(rawIcon, extensionDir) {
  let value = rawIcon;
  if (value && typeof value === 'object') {
    value =
      state.themeKind === 'light'
        ? value.light || value.dark
        : value.dark || value.light;
  }
  if (typeof value !== 'string') return {};
  const trimmed = value.trim();
  if (!trimmed) return {};
  if (trimmed.startsWith('$(') || trimmed.startsWith('codicon-')) {
    return { iconName: trimmed };
  }
  if (!trimmed.includes('/') && !trimmed.includes('\\') && !trimmed.includes('.')) {
    return { iconName: trimmed };
  }
  const resolved = resolveExtensionResource(extensionDir, trimmed);
  if (!resolved) return {};
  try {
    if (fs.existsSync(resolved)) return { icon: resolved };
  } catch (_err) {
    // Treat unreadable icon paths as missing so the workbench falls back.
  }
  return {};
}

function discoverExtensions() {
  invalidateExtensionCaches();
  const seenDirs = new Set();
  state.extensions = [];
  state.problemMatchers = new Map();
  state.problemPatterns = new Map();
  configContributionsBuilt = false;
  problemContributionsBuilt = false;
  const selectedById = new Map();
  const seenContainerIds = new Set();
  const seenViewIds = new Set();
  let orderCounter = 0;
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
    entries.sort((a, b) => {
      const left = String(a.name);
      const right = String(b.name);
      return left < right ? -1 : left > right ? 1 : 0;
    });
    const standardGroups = new Map();
    const candidates = [];
    for (const entry of entries) {
      const entryName = String(entry.name);
      const extensionDir = nodePath.join(resolvedDir, entryName);
      let isDir = entry.isDirectory();
      if (!isDir && entry.isSymbolicLink()) {
        try {
          isDir = fs.statSync(extensionDir).isDirectory();
        } catch (_err) {
          isDir = false;
        }
      }
      if (!isDir) continue;
      const order = orderCounter++;
      const folder = parseExtensionFolderName(entryName);
      if (folder) {
        const key = folder.folderId.toLowerCase();
        let group = standardGroups.get(key);
        if (!group) {
          group = { folderId: folder.folderId, candidates: [] };
          standardGroups.set(key, group);
        }
        const candidate = { entryName, extensionDir, version: folder.version, order };
        group.candidates.push(candidate);
        candidates.push({ standard: true, candidate, group });
      } else {
        candidates.push({
          standard: false,
          candidate: { entryName, extensionDir, order },
          group: null,
        });
      }
    }
    for (const group of standardGroups.values()) {
      let winner = group.candidates[0];
      for (let i = 1; i < group.candidates.length; i++) {
        const candidate = group.candidates[i];
        if (compareVersions(candidate.version, winner.version) > 0) winner = candidate;
      }
      const rest = group.candidates.filter((candidate) => candidate !== winner);
      rest.sort((a, b) => compareVersions(b.version, a.version) || a.order - b.order);
      group.winner = winner;
      group.tryOrder = [winner, ...rest];
      group.next = 0;
    }
    for (const item of candidates) {
      let record;
      if (item.standard) {
        if (item.candidate !== item.group.winner) continue;
        record = resolveExtensionGroup(item.group);
        if (!record) continue;
      } else {
        const parsed = readManifestFile(item.candidate.extensionDir);
        if (!parsed) continue;
        const identity = manifestIdentity(parsed.manifest, item.candidate.entryName);
        record = {
          ...item.candidate,
          manifest: parsed.manifest,
          raw: parsed.raw,
          name: identity.name,
          publisher: identity.publisher,
          id: identity.id,
          version:
            typeof parsed.manifest.version === 'string'
              ? parsed.manifest.version
              : '0.0.0',
        };
      }
      const idKey = record.id.trim().toLowerCase();
      const existing = selectedById.get(idKey);
      if (!existing || compareVersions(record.version, existing.version) > 0) {
        selectedById.set(idKey, record);
      }
    }
  }
  {
    const selected = Array.from(selectedById.values()).sort((a, b) => a.order - b.order);
    const declaredSubmenuIds = new Set();
    for (const record of selected) {
      const contributed =
        record.manifest &&
        record.manifest.contributes &&
        typeof record.manifest.contributes === 'object'
          ? record.manifest.contributes
          : null;
      if (!contributed || !Array.isArray(contributed.submenus)) continue;
      for (const item of contributed.submenus) {
        if (item && typeof item.id === 'string' && item.id.trim()) {
          declaredSubmenuIds.add(item.id.trim());
        }
      }
    }
    for (const record of selected) {
      const manifest = record.manifest;
      const extensionDir = record.extensionDir;
      const name = record.name;
      const publisher = record.publisher;
      const id = record.id;
      localizeManifest(manifest, extensionDir, record.raw);
      record.raw = null;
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
      const hasMain = typeof manifest.main === 'string' && manifest.main.trim().length > 0;
      const mainRel = hasMain ? manifest.main.trim() : '';
      const mainPath = hasMain ? nodePath.resolve(extensionDir, mainRel) : null;
      const enabled = !state.disabledExtensions.has(id.toLowerCase());
      const contributes =
        manifest.contributes && typeof manifest.contributes === 'object'
          ? manifest.contributes
          : null;
      const contributedCommands = [];
      const declaredCommands = [];
      const declaredCommandSet = new Set();
      const contributions = [];
      const rawCommands =
        contributes && Array.isArray(contributes.commands) ? contributes.commands : [];
      for (const item of rawCommands) {
        if (!item || typeof item.command !== 'string' || !item.command) continue;
        if (!declaredCommandSet.has(item.command)) {
          declaredCommandSet.add(item.command);
          declaredCommands.push(item.command);
        }
        if (!enabled) continue;
        const title = typeof item.title === 'string' ? item.title : item.command;
        const category = typeof item.category === 'string' ? item.category : undefined;
        const contribution = { command: item.command, title, extension: id };
        if (category) contribution.category = category;
        if (typeof item.enablement === 'string' && item.enablement.trim()) {
          contribution.enablement = item.enablement;
        }
        if (typeof item.shortTitle === 'string' && item.shortTitle.trim()) {
          contribution.shortTitle = item.shortTitle.trim();
        }
        if (typeof item.when === 'string' && item.when.trim()) {
          contribution.when = item.when;
        }
        if (typeof item.description === 'string' && item.description.trim()) {
          contribution.description = item.description.trim();
        }
        if (typeof item.callbackName === 'string' && item.callbackName.trim()) {
          contribution.callbackName = item.callbackName.trim();
        }
        const icon = resolveCommandIcon(item.icon, extensionDir);
        if (icon) contribution.icon = icon;
        contributions.push(contribution);
        contributedCommands.push(item.command);
      }
      const activationEvents = Array.isArray(manifest.activationEvents)
        ? manifest.activationEvents.filter((e) => typeof e === 'string')
        : [];
      const activationEventSet = new Set(activationEvents);
      const addActivationEvent = (event) => {
        if (event && !activationEventSet.has(event)) {
          activationEventSet.add(event);
          activationEvents.push(event);
        }
      };
      // Implicit activation events generated from contributions (VS Code
      // 1.74+): commands, declared languages, and views activate their
      // extension when used even without explicit activationEvents entries.
      if (enabled && contributes) {
        for (const command of contributedCommands) addActivationEvent(`onCommand:${command}`);
        if (Array.isArray(contributes.languages)) {
          for (const item of contributes.languages) {
            if (item && typeof item.id === 'string' && item.id.trim()) {
              addActivationEvent(`onLanguage:${item.id.trim()}`);
            }
          }
        }
        const rawViewsForActivation =
          contributes.views &&
          typeof contributes.views === 'object' &&
          !Array.isArray(contributes.views)
            ? contributes.views
            : {};
        for (const list of Object.values(rawViewsForActivation)) {
          if (!Array.isArray(list)) continue;
          for (const item of list) {
            if (item && typeof item.id === 'string' && item.id.trim()) {
              addActivationEvent(`onView:${item.id.trim()}`);
            }
          }
        }
        if (Array.isArray(contributes.customEditors)) {
          for (const item of contributes.customEditors) {
            if (item && typeof item.viewType === 'string' && item.viewType.trim()) {
              addActivationEvent(`onCustomEditor:${item.viewType.trim()}`);
            }
          }
        }
      }
      // Theme and icon-theme contributions are resolved to absolute paths at
      // discovery time so the workbench can apply them without activating the
      // extension's main module.
      const themes = [];
      const rawThemes =
        enabled && contributes && Array.isArray(contributes.themes) ? contributes.themes : [];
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
        enabled && contributes && Array.isArray(contributes.iconThemes)
          ? contributes.iconThemes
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
      const viewWelcomes = [];
      const customEditors = [];
      const submenus = [];
      const icons = [];
      if (
        enabled &&
        contributes &&
        contributes.icons &&
        typeof contributes.icons === 'object' &&
        !Array.isArray(contributes.icons)
      ) {
        for (const [rawId, rawIcon] of Object.entries(contributes.icons)) {
          if (icons.length >= 1024) break;
          if (!rawIcon || typeof rawIcon !== 'object' || Array.isArray(rawIcon)) continue;
          const iconId = String(rawId).trim();
          if (!iconId || isUnsafeKey(iconId)) continue;
          const entry = { id: iconId, extension: id };
          if (typeof rawIcon.description === 'string' && rawIcon.description.trim()) {
            entry.description = rawIcon.description.trim();
          }
          for (const variant of ['default', 'dark', 'light']) {
            const rawFontDef = rawIcon[variant];
            if (!rawFontDef || typeof rawFontDef !== 'object' || Array.isArray(rawFontDef)) {
              continue;
            }
            if (
              typeof rawFontDef.fontPath !== 'string' ||
              !rawFontDef.fontPath.trim() ||
              typeof rawFontDef.fontCharacter !== 'string' ||
              !rawFontDef.fontCharacter.trim()
            ) {
              continue;
            }
            const resolvedFontPath = resolveExtensionResource(extensionDir, rawFontDef.fontPath);
            if (!resolvedFontPath) continue;
            entry[variant] = {
              fontPath: resolvedFontPath,
              fontCharacter: rawFontDef.fontCharacter,
            };
          }
          if (!entry.default && !entry.dark && !entry.light) continue;
          icons.push(entry);
        }
      }
      if (enabled && contributes) {
        const containersByLocation =
          contributes.viewsContainers &&
          typeof contributes.viewsContainers === 'object' &&
          !Array.isArray(contributes.viewsContainers)
            ? contributes.viewsContainers
            : {};
        for (const location of ['activitybar', 'panel', 'secondarySidebar']) {
          const rawContainers = Array.isArray(containersByLocation[location])
            ? containersByLocation[location]
            : [];
          for (const item of rawContainers) {
            if (!item || typeof item.id !== 'string' || !item.id.trim()) continue;
            const containerId = item.id.trim();
            if (seenContainerIds.has(containerId)) continue;
            seenContainerIds.add(containerId);
            const container = {
              id: containerId,
              location,
              title:
                typeof item.title === 'string' && item.title.trim() ? item.title.trim() : containerId,
              extension: id,
            };
            const containerIcon = resolveContributionIcon(item.icon, extensionDir);
            if (containerIcon.icon) container.icon = containerIcon.icon;
            if (containerIcon.iconName) container.iconName = containerIcon.iconName;
            if (typeof item.when === 'string' && item.when.trim()) {
              container.when = item.when.trim();
            }
            viewContainers.push(container);
          }
        }
        const rawWelcomes = Array.isArray(contributes.viewsWelcome)
          ? contributes.viewsWelcome
          : [];
        for (const item of rawWelcomes) {
          if (!item || typeof item !== 'object') continue;
          const view = typeof item.view === 'string' ? item.view.trim() : '';
          const contents = typeof item.contents === 'string' ? item.contents : '';
          if (!view || !contents.trim()) continue;
          const welcome = { view, contents, extension: id };
          if (typeof item.when === 'string' && item.when.trim()) {
            welcome.when = item.when.trim();
          }
          viewWelcomes.push(welcome);
        }
        const rawCustomEditors = Array.isArray(contributes.customEditors)
          ? contributes.customEditors
          : [];
        for (const item of rawCustomEditors) {
          if (!item || typeof item !== 'object') continue;
          const viewType = typeof item.viewType === 'string' ? item.viewType.trim() : '';
          if (!viewType) continue;
          const displayName =
            typeof item.displayName === 'string' && item.displayName.trim()
              ? item.displayName.trim()
              : viewType;
          const rawSelectors = Array.isArray(item.selector)
            ? item.selector
            : item.selector && typeof item.selector === 'object'
              ? [item.selector]
              : Array.isArray(item.selectors)
                ? item.selectors
                : item.selectors && typeof item.selectors === 'object'
                  ? [item.selectors]
                  : [];
          const selectors = [];
          for (const rawSelector of rawSelectors) {
            if (!rawSelector || typeof rawSelector !== 'object') continue;
            const selector = {};
            for (const field of ['filenamePattern', 'glob', 'scheme', 'language']) {
              if (typeof rawSelector[field] === 'string' && rawSelector[field].trim()) {
                selector[field] = rawSelector[field].trim();
              }
            }
            if (Object.keys(selector).length > 0) selectors.push(selector);
          }
          if (selectors.length === 0) continue;
          const editor = { viewType, displayName, selectors, extension: id };
          if (typeof item.priority === 'string' && item.priority.trim()) {
            editor.priority = item.priority.trim();
          }
          customEditors.push(editor);
        }
        const rawSubmenus = Array.isArray(contributes.submenus)
          ? contributes.submenus
          : [];
        for (const item of rawSubmenus) {
          if (!item || typeof item !== 'object') continue;
          const submenuId = typeof item.id === 'string' ? item.id.trim() : '';
          if (!submenuId) continue;
          const submenu = {
            id: submenuId,
            label:
              typeof item.label === 'string' && item.label.trim() ? item.label.trim() : submenuId,
            extension: id,
          };
          const submenuIcon = resolveCommandIcon(item.icon, extensionDir);
          if (submenuIcon) {
            submenu.icon = submenuIcon;
          }
          submenus.push(submenu);
        }
        const rawViews =
          contributes.views &&
          typeof contributes.views === 'object' &&
          !Array.isArray(contributes.views)
            ? contributes.views
            : {};
        for (const [container, list] of Object.entries(rawViews)) {
          if (!Array.isArray(list)) continue;
          for (const item of list) {
            if (!item || typeof item.id !== 'string' || !item.id.trim()) continue;
            const viewId = item.id.trim();
            if (seenViewIds.has(viewId)) continue;
            seenViewIds.add(viewId);
            const view = {
              id: viewId,
              name:
                typeof item.name === 'string' && item.name.trim() ? item.name.trim() : viewId,
              container: String(container),
              type: typeof item.type === 'string' && item.type ? item.type : 'tree',
              extension: id,
            };
            const viewIcon = resolveContributionIcon(item.icon, extensionDir);
            if (viewIcon.icon) view.icon = viewIcon.icon;
            if (viewIcon.iconName) view.iconName = viewIcon.iconName;
            if (typeof item.when === 'string' && item.when.trim()) {
              view.when = item.when.trim();
            }
            if (
              typeof item.visibility === 'string' &&
              ['visible', 'hidden', 'collapsed'].includes(item.visibility.trim())
            ) {
              view.visibility = item.visibility.trim();
            }
            if (typeof item.contextualTitle === 'string' && item.contextualTitle.trim()) {
              view.contextualTitle = item.contextualTitle.trim();
            }
            if (typeof item.initialSize === 'number' && Number.isFinite(item.initialSize)) {
              view.initialSize = item.initialSize;
            }
            if (typeof item.group === 'string' && item.group.trim()) {
              view.group = item.group.trim();
            }
            if (typeof item.remoteName === 'string' && item.remoteName.trim()) {
              view.remoteName = item.remoteName.trim();
            } else if (Array.isArray(item.remoteName)) {
              const remoteNames = item.remoteName
                .filter((name) => typeof name === 'string' && name.trim())
                .map((name) => name.trim());
              if (remoteNames.length > 0) view.remoteName = remoteNames;
            }
            if (
              typeof item.accessibilityHelpContent === 'string' &&
              item.accessibilityHelpContent.trim()
            ) {
              view.accessibilityHelpContent = item.accessibilityHelpContent;
            }
            views.push(view);
          }
        }
      }
      const keybindings = [];
      if (enabled && contributes) {
        const rawKeybindings = Array.isArray(contributes.keybindings)
          ? contributes.keybindings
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
      if (enabled && contributes) {
        const rawLanguages = Array.isArray(contributes.languages)
          ? contributes.languages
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
            const configuration = resolveExtensionResource(extensionDir, item.configuration);
            if (configuration) language.configuration = configuration;
          }
          languages.push(language);
        }
        const rawGrammars = Array.isArray(contributes.grammars)
          ? contributes.grammars
          : [];
        for (const item of rawGrammars) {
          if (!item || typeof item !== 'object') continue;
          if (typeof item.path !== 'string' || !item.path.trim()) continue;
          if (typeof item.scopeName !== 'string' || !item.scopeName.trim()) continue;
          const grammarPath = resolveExtensionResource(extensionDir, item.path);
          if (!grammarPath) continue;
          const grammar = {
            scopeName: item.scopeName.trim(),
            path: grammarPath,
            extension: id,
          };
          if (typeof item.language === 'string' && item.language.trim()) {
            grammar.language = item.language.trim();
          }
          grammars.push(grammar);
        }
      }
      const chatParticipants = [];
      if (enabled && contributes) {
        const rawParticipants = Array.isArray(contributes.chatParticipants)
          ? contributes.chatParticipants
          : [];
        for (const item of rawParticipants) {
          if (!item || typeof item !== 'object') continue;
          const pid = typeof item.id === 'string' ? item.id.trim() : '';
          if (!pid) continue;
          const name =
            typeof item.name === 'string' && item.name.trim() ? item.name.trim() : pid;
          const readParticipantList = (value) => {
            const out = [];
            if (!Array.isArray(value)) return out;
            for (const raw of value) {
              if (typeof raw !== 'string') continue;
              const trimmed = raw.trim();
              if (!trimmed || trimmed.length > 64) continue;
              if (!out.includes(trimmed)) out.push(trimmed);
              if (out.length >= 16) break;
            }
            return out;
          };
          const locations = readParticipantList(item.locations);
          const modes = readParticipantList(item.modes);
          const participant = {
            id: pid,
            name,
            fullName:
              typeof item.fullName === 'string' && item.fullName.trim()
                ? item.fullName.trim()
                : name,
            description: typeof item.description === 'string' ? item.description : '',
            isSticky: Boolean(item.isSticky),
            isDefault: Boolean(item.isDefault),
            extension: id,
          };
          if (locations.length) participant.locations = locations;
          if (modes.length) participant.modes = modes;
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
      if (enabled && contributes) {
        const rawMenus = contributes.menus;
        if (rawMenus && typeof rawMenus === 'object' && !Array.isArray(rawMenus)) {
          for (const [location, list] of Object.entries(rawMenus)) {
            if (!Array.isArray(list)) continue;
            if (
              state.workbench &&
              !WORKBENCH_MENU_LOCATIONS.has(location) &&
              !declaredSubmenuIds.has(location)
            ) {
              continue;
            }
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
              const menuIcon = resolveCommandIcon(item.icon, extensionDir);
              if (menuIcon) {
                menu.icon = menuIcon;
              }
              menus.push(menu);
            }
          }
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
        hasMain,
        activationEvents,
        declaredCommands,
        contributedCommands,
        contributions,
        themes,
        iconThemes,
        icons,
        viewContainers,
        views,
        viewWelcomes,
        customEditors,
        submenus,
        keybindings,
        menus,
        languages,
        grammars,
        chatParticipants,
        disabled: !enabled,
        activated: false,
        failed: false,
        failedReason: null,
        activating: null,
        api: undefined,
      });
    }
  }
}

// Resolve an extension `main` the same way Node/VS Code do: the manifest
// commonly omits the `.js` suffix (e.g. `./out/client/extension`) and may point
// at a directory with an index.js. Discovery resolves eagerly so activation
// does not need to touch the filesystem on every command.
function resolveExtensionModulePath(mainPath) {
  if (!mainPath) return null;
  try {
    if (fs.statSync(mainPath).isFile()) return mainPath;
  } catch (_err) {
    // Fall through to Node resolution.
  }
  try {
    const resolved = require.resolve(mainPath);
    return typeof resolved === 'string' ? resolved : null;
  } catch (_err) {
    return null;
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
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      return sanitizeSettingsObject(parsed);
    }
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
      if (isUnsafeKey(k)) return defaultValue;
      return Object.prototype.hasOwnProperty.call(data, k) ? data[k] : defaultValue;
    },
    update(key, value) {
      const k = String(key);
      if (isUnsafeKey(k)) return Promise.resolve();
      if (value === undefined) {
        if (!Object.prototype.hasOwnProperty.call(data, k)) return Promise.resolve();
        delete data[k];
      } else {
        const safe = sanitizeJsonValue(value, new Set(), 0);
        if (safe === undefined) return Promise.resolve();
        defineSafeKey(data, k, safe);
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
      return Array.from(data.keys()).filter((key) => !isUnsafeKey(key));
    },
    get(key, defaultValue) {
      const k = String(key);
      if (isUnsafeKey(k)) return defaultValue;
      return data.has(k) ? data.get(k) : defaultValue;
    },
    update(key, value) {
      const k = String(key);
      if (isUnsafeKey(k)) return Promise.resolve();
      if (value === undefined) data.delete(k);
      else {
        const safe = sanitizeJsonValue(value, new Set(), 0);
        if (safe === undefined) return Promise.resolve();
        data.set(k, safe);
      }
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
      const k = String(key);
      if (isUnsafeKey(k)) return Promise.resolve(undefined);
      const data = readJsonObject(filePath);
      return Promise.resolve(
        Object.prototype.hasOwnProperty.call(data, k) ? String(data[k]) : undefined
      );
    },
    store(key, value) {
      const k = String(key);
      if (isUnsafeKey(k)) return Promise.resolve();
      const data = readJsonObject(filePath);
      defineSafeKey(data, k, String(value));
      persist(data);
      fire(k);
      return Promise.resolve();
    },
    delete(key) {
      const k = String(key);
      if (isUnsafeKey(k)) return Promise.resolve();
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

function extensionKindValue(ext) {
  const manifest = ext && ext.manifest;
  const raw = manifest && manifest.extensionKind;
  const kinds = Array.isArray(raw) ? raw : typeof raw === 'string' ? [raw] : [];
  const normalized = kinds
    .filter((kind) => typeof kind === 'string')
    .map((kind) => kind.toLowerCase());
  // vscode.ExtensionKind: UI = 1, Workspace = 2.
  if (normalized.includes('ui')) return 1;
  if (normalized.includes('workspace')) return 2;
  return ext && ext.hasMain ? 2 : 1;
}

function makeExtensionObject(ext) {
  const shim = ensureVscode();
  const Uri = shim && shim.Uri;
  const extensionUri = Uri && ext.dir ? Uri.file(ext.dir) : undefined;
  return {
    id: ext.id,
    extensionPath: ext.dir,
    extensionUri,
    packageJSON: ext.manifest || {},
    extensionKind: extensionKindValue(ext),
    get isActive() {
      return Boolean(ext.activated);
    },
    get exports() {
      return ext.api;
    },
    activate() {
      return activateExtension(ext);
    },
  };
}

function makeEnvironmentVariableCollection() {
  const entries = new Map();
  const collection = {
    persistent: false,
    description: '',
    replace(variable, value) {
      entries.set(String(variable), { type: 1, value: String(value) });
    },
    append(variable, value) {
      entries.set(String(variable), { type: 2, value: String(value) });
    },
    prepend(variable, value) {
      entries.set(String(variable), { type: 3, value: String(value) });
    },
    get(variable) {
      return entries.get(String(variable));
    },
    delete(variable) {
      entries.delete(String(variable));
    },
    clear() {
      entries.clear();
    },
    forEach(callback, thisArg) {
      for (const [variable, mutator] of entries) {
        callback.call(thisArg, variable, mutator, collection);
      }
    },
    [Symbol.iterator]() {
      return entries.entries();
    },
  };
  return collection;
}

function makeExtensionContext(ext) {
  const shim = ensureVscode();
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
  if (!ext.extensionObject) ext.extensionObject = makeExtensionObject(ext);
  const environmentVariableCollection = makeEnvironmentVariableCollection();
  const scopedEnvironmentCollections = new Map();
  environmentVariableCollection.getScoped = (scope) => {
    const folderKey =
      scope && scope.workspaceFolder && scope.workspaceFolder.uri
        ? String(scope.workspaceFolder.uri.toString())
        : '*';
    let scoped = scopedEnvironmentCollections.get(folderKey);
    if (!scoped) {
      scoped = makeEnvironmentVariableCollection();
      scopedEnvironmentCollections.set(folderKey, scoped);
    }
    return scoped;
  };
  return {
    subscriptions: [],
    extension: ext.extensionObject,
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
    environmentVariableCollection,
  };
}

function activateExtension(ext) {
  if (ext.disabled) return Promise.resolve(undefined);
  if (ext.activated) return Promise.resolve(ext.api);
  if (ext.failed) return Promise.resolve(undefined);
  if (ext.activating) return ext.activating;
  ensureVscode();
  ext.activating = extensionOwner.run(ext, async () => {
    try {
      let mod = null;
      if (ext.hasMain) {
        const resolvedMain = resolveExtensionModulePath(ext.mainPath);
        if (!resolvedMain) {
          throw new Error(`main file not found: ${ext.mainRel}`);
        }
        mod = await loadExtensionModule(resolvedMain);
      }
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
      const reason = describeError(err);
      ext.failed = true;
      ext.activated = false;
      ext.failedReason = reason;
      removeCommandsOwnedBy(ext.id);
      log(`[${ext.id}] activation failed: ${err && err.stack ? err.stack : err}`);
      send({ type: 'extensionFailed', id: ext.id, error: reason });
    } finally {
      ext.activating = null;
    }
    return ext.api;
  });
  return ext.activating;
}

function deactivateExtension(ext) {
  if (!ext || !ext.activated) return Promise.resolve();
  const deactivateFn =
    ext.module && typeof ext.module.deactivate === 'function'
      ? ext.module.deactivate
      : undefined;
  ext.activated = false;
  if (!deactivateFn) return Promise.resolve();
  let timer = null;
  const timeout = new Promise((resolve) => {
    timer = setTimeout(() => resolve(undefined), 900);
    if (timer && typeof timer.unref === 'function') timer.unref();
  });
  return Promise.race([Promise.resolve().then(() => deactivateFn(ext.context)), timeout])
    .catch((err) => {
      const message = `[${ext.id}] deactivate failed: ${err && err.stack ? err.stack : err}`;
      if (hostShuttingDown) logShutdownError(message);
      else log(message);
    })
    .finally(() => {
      if (timer) clearTimeout(timer);
    });
}

function removeCommandsOwnedBy(owner) {
  const removed = [];
  for (const [id, entry] of Array.from(state.commands.entries())) {
    let touched = false;
    let head = entry;
    while (head && head.owner === owner) {
      head = head.previous || null;
      touched = true;
    }
    if (!head) {
      if (touched) {
        state.commands.delete(id);
        removed.push(id);
      }
      continue;
    }
    let cursor = head;
    while (cursor.previous) {
      if (cursor.previous.owner === owner) {
        cursor.previous = cursor.previous.previous || null;
        touched = true;
      } else {
        cursor = cursor.previous;
      }
    }
    if (head !== entry) state.commands.set(id, head);
    if (touched) removed.push(id);
  }
  for (const id of removed) {
    if (!state.commands.has(id)) state.failedCommands.set(id, owner);
  }
}

function findExtensionById(id) {
  const wanted = String(id || '').toLowerCase();
  return extensionIndex().get(wanted);
}

const BUILTIN_WORKBENCH_VIEWS = new Set([
  'explorer',
  'search',
  'scm',
  'debug',
  'run',
  'extensions',
  'terminal',
]);

function findContributedView(viewId) {
  for (const ext of state.extensions) {
    if (ext.disabled || !Array.isArray(ext.views)) continue;
    if (ext.views.some((view) => view && view.id === viewId)) return true;
  }
  return false;
}

function findContributedContainer(containerId) {
  for (const ext of state.extensions) {
    if (ext.disabled || !Array.isArray(ext.viewContainers)) continue;
    if (ext.viewContainers.some((container) => container && container.id === containerId)) {
      return true;
    }
  }
  return false;
}

const INLINE_CHAT_MESSAGE_LIMIT = 64 * 1024;
const INLINE_CHAT_ATTACHMENT_LIMIT = 4096;
const INLINE_CHAT_MAX_ATTACHMENTS = 16;
const INLINE_CHAT_POSITION_LIMIT = 0xffffffff;

function inlineChatPosition(value) {
  if (!value || typeof value !== 'object') return undefined;
  if (typeof value.line !== 'number' || typeof value.character !== 'number') return undefined;
  if (!Number.isFinite(value.line) || !Number.isFinite(value.character)) return undefined;
  const clamp = (n) => Math.max(0, Math.min(Math.trunc(n), INLINE_CHAT_POSITION_LIMIT));
  return { line: clamp(value.line), character: clamp(value.character) };
}

function inlineChatRange(value) {
  if (!value || typeof value !== 'object') return undefined;
  const start = inlineChatPosition(value.start);
  const end = inlineChatPosition(value.end);
  if (!start || !end) return undefined;
  if (start.line > end.line || (start.line === end.line && start.character > end.character)) {
    return { start: end, end: start };
  }
  return { start, end };
}

function inlineChatSelection(value) {
  if (!value || typeof value !== 'object') return undefined;
  if (!('anchor' in value) || !('active' in value)) return undefined;
  const anchor = inlineChatPosition(value.anchor);
  const active = inlineChatPosition(value.active);
  if (!anchor || !active) return undefined;
  return { anchor, active };
}

function inlineChatAttachment(value) {
  let text;
  if (typeof value === 'string') {
    text = value;
  } else if (value && typeof value === 'object') {
    if (typeof value.fsPath === 'string' && value.fsPath) {
      text = value.fsPath;
    } else if (typeof value.toString === 'function') {
      const rendered = value.toString();
      if (rendered && rendered !== '[object Object]') text = rendered;
    }
  }
  if (typeof text !== 'string' || !text) return undefined;
  if (text.length > INLINE_CHAT_ATTACHMENT_LIMIT) {
    text = text.slice(0, INLINE_CHAT_ATTACHMENT_LIMIT);
  }
  return text;
}

// `vscode.editorChat.start` / `inlineChat.start` take a single
// `InlineChatRunOptions` object. VS Code rejects the whole options object when
// any field has the wrong shape and still opens the inline chat; mirror that so
// malformed extension arguments never produce a partial session.
function normalizeInlineChatStartOptions(args) {
  const raw = Array.isArray(args) ? args[0] : undefined;
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return {};
  const out = {};
  if (raw.message !== undefined) {
    if (typeof raw.message !== 'string') return {};
    out.message = raw.message.slice(0, INLINE_CHAT_MESSAGE_LIMIT);
  }
  if (raw.autoSend !== undefined) {
    if (typeof raw.autoSend !== 'boolean') return {};
    out.autoSend = raw.autoSend;
  }
  if (raw.initialRange !== undefined) {
    const range = inlineChatRange(raw.initialRange);
    if (!range) return {};
    out.initialRange = range;
  }
  if (raw.initialSelection !== undefined) {
    const selection = inlineChatSelection(raw.initialSelection);
    if (!selection) return {};
    out.initialSelection = selection;
  }
  if (raw.position !== undefined) {
    const position = inlineChatPosition(raw.position);
    if (!position) return {};
    out.position = position;
  }
  if (raw.attachments !== undefined) {
    if (!Array.isArray(raw.attachments)) return {};
    const attachments = [];
    for (const item of raw.attachments) {
      const attachment = inlineChatAttachment(item);
      if (!attachment) return {};
      attachments.push(attachment);
      if (attachments.length >= INLINE_CHAT_MAX_ATTACHMENTS) break;
    }
    if (attachments.length) out.attachments = attachments;
  }
  return out;
}

// VS Code registers synthetic commands for every contributed view
// (`<viewId>.focus`) and view container (`workbench.view.extension.<id>`).
// Extensions invoke them frequently (GitLens focuses its views during
// startup); forward the reveal/focus request to the workbench instead of
// treating the command as missing. Returns null when `command` is not a
// synthetic workbench command so normal extension lookup still applies.
function runBuiltinCommand(command, args) {
  const id = String(command === undefined || command === null ? '' : command);
  if (id === '_workbench.getRecentlyOpened') {
    return { result: { workspaces: [] } };
  }
  if (id === 'workbench.action.chat.open') {
    const raw = Array.isArray(args) ? args[0] : undefined;
    let opts = null;
    if (typeof raw === 'string') opts = { query: raw };
    else if (raw && typeof raw === 'object' && !Array.isArray(raw)) opts = raw;
    const event = { type: 'chatOpen' };
    if (opts) {
      if (typeof opts.query === 'string') event.query = opts.query;
      if (opts.isPartialQuery === true) event.isPartialQuery = true;
      if (opts.preserveInput === true) event.preserveInput = true;
      if (typeof opts.mode === 'string' && opts.mode.trim()) {
        event.mode = opts.mode.trim();
      }
      if (Array.isArray(opts.previousRequests)) {
        const previousRequests = [];
        for (const item of opts.previousRequests) {
          if (!item || typeof item !== 'object') continue;
          const request =
            item.request === undefined || item.request === null ? '' : String(item.request);
          const response =
            item.response === undefined || item.response === null ? '' : String(item.response);
          previousRequests.push({ request, response });
          if (previousRequests.length >= 100) break;
        }
        if (previousRequests.length) event.previousRequests = previousRequests;
      }
    }
    send(event);
    return { result: undefined };
  }
  if (
    id === 'vscode.editorChat.start' ||
    id === 'inlineChat.start' ||
    id === 'interactiveEditor.start'
  ) {
    const options = normalizeInlineChatStartOptions(args);
    send(Object.assign({ type: 'inlineChatStart' }, options));
    return { result: undefined };
  }
  let target = null;
  if (id.startsWith('workbench.view.extension.')) {
    const containerId = id.slice('workbench.view.extension.'.length);
    if (containerId && findContributedContainer(containerId)) {
      target = { containerId };
    }
  } else if (id.startsWith('workbench.view.')) {
    const containerId = id.slice('workbench.view.'.length);
    if (BUILTIN_WORKBENCH_VIEWS.has(containerId)) {
      target = { containerId };
    }
  } else if (id.endsWith('.focus') && id.length > '.focus'.length) {
    const viewId = id.slice(0, -'.focus'.length);
    if (viewId && findContributedView(viewId)) {
      target = { viewId };
    }
  }
  if (!target) return null;
  const options = Array.isArray(args) ? args[0] : undefined;
  const preserveFocus = Boolean(
    options && typeof options === 'object' && options.preserveFocus === true
  );
  if (target.viewId) {
    send({ type: 'focusView', viewId: target.viewId, preserveFocus });
  } else {
    send({ type: 'focusViewContainer', containerId: target.containerId, preserveFocus });
  }
  return { result: undefined };
}

async function resolveCommand(command) {
  let entry = state.commands.get(command);
  if (entry) return entry;
  const activationEvent = `onCommand:${command}`;
  const declaresCommand = (ext) =>
    ext.activationEvents.includes(activationEvent) ||
    (Array.isArray(ext.declaredCommands) && ext.declaredCommands.includes(command)) ||
    ext.contributedCommands.includes(command);
  const candidates = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      !ext.activated &&
      !ext.failed &&
      declaresCommand(ext)
  );
  for (const ext of candidates) {
    await activateExtension(ext);
    entry = state.commands.get(command);
    if (entry) return entry;
  }
  entry = state.commands.get(command);
  if (entry) return entry;
  const contributors = state.extensions.filter(declaresCommand);
  const failed = contributors.find((ext) => ext.failed);
  if (failed) {
    const reason = failed.failedReason || 'activation failed';
    throw new Error(
      `command '${command}' is unavailable because extension '${failed.id}' failed to activate: ${reason}`
    );
  }
  const disabled = contributors.find((ext) => ext.disabled);
  if (disabled) {
    throw new Error(
      `command '${command}' is unavailable because extension '${disabled.id}' is disabled`
    );
  }
  const failedOwner = state.failedCommands.get(command);
  if (failedOwner) {
    const failedExt = findExtensionById(failedOwner);
    if (failedExt && failedExt.failed) {
      const reason = failedExt.failedReason || 'activation failed';
      throw new Error(
        `command '${command}' is unavailable because extension '${failedExt.id}' failed to activate: ${reason}`
      );
    }
  }
  const unregistered = contributors.find((ext) => ext.activated);
  if (unregistered) {
    throw new Error(
      `command '${command}' was not registered by extension '${unregistered.id}' after activation`
    );
  }
  throw new Error(`command '${command}' not found`);
}

function activateStartupExtensions() {
  const eager = state.extensions.filter(
    (ext) =>
      !ext.disabled &&
      (ext.activationEvents.includes('*') || ext.activationEvents.includes('onStartupFinished'))
  );
  if (eager.length === 0) return Promise.resolve([]);
  return new Promise((resolve) => {
    const running = [];
    let index = 0;
    let finished = false;
    const finish = () => {
      if (finished) return;
      finished = true;
      resolve(running);
    };
    const startNext = () => {
      if (finished) return;
      if (hostShuttingDown || state.shuttingDown) {
        finish();
        return;
      }
      if (index >= eager.length) {
        Promise.all(running).then(finish);
        return;
      }
      const ext = eager[index++];
      running.push(
        activateExtension(ext).catch((err) =>
          log(`startup activation error: ${err && err.stack ? err.stack : err}`)
        )
      );
      if (index < eager.length) {
        // Start at most one extension per event-loop turn so Ready flushes and
        // host messages (commands, pings) interleave with heavy bundle loads.
        setImmediate(startNext);
      } else {
        Promise.all(running).then(finish);
      }
    };
    startNext();
  });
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
  const safe = sanitizeJsonValue(metadata, new Set(), 0);
  return safe === undefined ? null : safe;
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

const MAX_CHAT_PART_EDITS = 64;
const MAX_CHAT_PART_FILE_OPS = 16;
const MAX_CHAT_PART_EDIT_TEXT_BYTES = 64 * 1024;
const MAX_CHAT_PART_PATH_BYTES = 4 * 1024;
const MAX_CHAT_PART_EDIT_URI_BYTES = 4 * 1024;
const MAX_CHAT_EDIT_POSITION = 0xffffffff;

function chatStringBytes(value) {
  return Buffer.byteLength(String(value), 'utf8');
}

function chatPathWithinLimit(path) {
  return typeof path === 'string' && path.length > 0 && chatStringBytes(path) <= MAX_CHAT_PART_PATH_BYTES;
}

function chatAbsolutePath(value) {
  if (typeof value !== 'string' || !value || value.includes('\0')) return undefined;
  if (/^[A-Za-z][A-Za-z0-9+.-]*:/.test(value)) return undefined;
  if (!nodePath.isAbsolute(value)) return undefined;
  return value;
}

function chatPathFromString(value) {
  if (typeof value !== 'string' || !value || value.includes('\0')) return undefined;
  if (/^[A-Za-z][A-Za-z0-9+.-]*:/.test(value)) {
    if (!/^file:/i.test(value)) return undefined;
    try {
      const url = new URL(value);
      if (url.protocol !== 'file:') return undefined;
      return chatAbsolutePath(fileURLToPath(url));
    } catch (_err) {
      return undefined;
    }
  }
  return chatAbsolutePath(value);
}

function chatPathFromValue(value) {
  if (value === undefined || value === null) return undefined;
  if (typeof value === 'string') return chatPathFromString(value);
  if (typeof value !== 'object') return undefined;
  let scheme;
  try {
    scheme = value.scheme;
  } catch (_err) {
    scheme = undefined;
  }
  if (typeof scheme === 'string') {
    if (scheme.toLowerCase() !== 'file') return undefined;
    let fsPath;
    try {
      fsPath = value.fsPath;
    } catch (_err) {
      fsPath = undefined;
    }
    if (typeof fsPath === 'string' && fsPath) return chatAbsolutePath(fsPath);
    let pathText;
    try {
      pathText = value.path;
    } catch (_err) {
      pathText = undefined;
    }
    if (typeof pathText === 'string' && pathText) return chatAbsolutePath(pathText);
    return undefined;
  }
  let fsPath;
  try {
    fsPath = value.fsPath;
  } catch (_err) {
    fsPath = undefined;
  }
  if (typeof fsPath === 'string' && fsPath) return chatAbsolutePath(fsPath);
  let pathText;
  try {
    pathText = value.path;
  } catch (_err) {
    pathText = undefined;
  }
  if (typeof pathText === 'string' && pathText) return chatAbsolutePath(pathText);
  return undefined;
}

function chatEditPosition(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  let line;
  let character;
  try {
    line = value.line;
    character = value.character;
  } catch (_err) {
    return null;
  }
  if (typeof line !== 'number' || typeof character !== 'number') return null;
  if (!Number.isFinite(line) || !Number.isFinite(character)) return null;
  if (line < 0 || character < 0) return null;
  const truncLine = Math.trunc(line);
  const truncCharacter = Math.trunc(character);
  if (truncLine > MAX_CHAT_EDIT_POSITION || truncCharacter > MAX_CHAT_EDIT_POSITION) return null;
  return { line: truncLine, character: truncCharacter };
}

function chatEditRange(startValue, endValue) {
  const start = chatEditPosition(startValue);
  const end = chatEditPosition(endValue);
  if (!start || !end) return null;
  if (
    start.line > end.line ||
    (start.line === end.line && start.character > end.character)
  ) {
    return null;
  }
  return { start, end };
}

function chatWorkspaceEditParts(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value) || typeof value.entries !== 'function') {
    return null;
  }
  let entries;
  try {
    entries = value.entries();
  } catch (_err) {
    return null;
  }
  if (!Array.isArray(entries)) return null;
  let fileOperations = [];
  try {
    fileOperations = Array.isArray(value._fileOps) ? value._fileOps : [];
  } catch (_err) {
    return null;
  }
  return { entries, fileOperations };
}

function unpackChatEditSource(source) {
  if (!source || typeof source !== 'object') return null;
  const direct = chatWorkspaceEditParts(source);
  if (direct) return direct;
  if (Array.isArray(source)) return { entries: source, fileOperations: [] };

  let hiddenWorkspaceEdit;
  try {
    hiddenWorkspaceEdit = source._workspaceEdit;
  } catch (_err) {
    hiddenWorkspaceEdit = undefined;
  }
  if (hiddenWorkspaceEdit !== undefined) {
    const nested = chatWorkspaceEditParts(hiddenWorkspaceEdit);
    if (nested) return nested;
  }

  let editProp;
  try {
    editProp = source.edit;
  } catch (_err) {
    editProp = undefined;
  }
  if (editProp !== undefined && editProp !== null) {
    const nested = chatWorkspaceEditParts(editProp);
    if (nested) {
      let extra = [];
      try {
        extra = Array.isArray(source.fileOperations) ? source.fileOperations : [];
      } catch (_err) {
        extra = [];
      }
      if (nested.fileOperations.length === 0 && extra.length) {
        return { entries: nested.entries, fileOperations: extra };
      }
      return nested;
    }
    if (Array.isArray(editProp)) {
      let fileOperations = [];
      try {
        if (Array.isArray(source.fileOperations)) fileOperations = source.fileOperations;
        else if (Array.isArray(source._fileOps)) fileOperations = source._fileOps;
      } catch (_err) {
        fileOperations = [];
      }
      return { entries: editProp, fileOperations };
    }
  }

  let editsProp;
  try {
    editsProp = source.edits;
  } catch (_err) {
    editsProp = undefined;
  }
  if (editsProp !== undefined) {
    const nested = chatWorkspaceEditParts(editsProp);
    if (nested) return nested;
    if (Array.isArray(editsProp)) {
      let fileOperations = [];
      try {
        if (Array.isArray(source.fileOperations)) fileOperations = source.fileOperations;
        else if (Array.isArray(source._fileOps)) fileOperations = source._fileOps;
      } catch (_err) {
        fileOperations = [];
      }
      return { entries: editsProp, fileOperations };
    }
  }
  if (
    editsProp === undefined &&
    typeof source.kind === 'string' &&
    (source.kind === 'textEdit' || source.kind === 'workspaceEdit')
  ) {
    let fileOperations;
    try {
      if (Array.isArray(source.fileOperations)) fileOperations = source.fileOperations;
      else if (Array.isArray(source._fileOps)) fileOperations = source._fileOps;
    } catch (_err) {
      fileOperations = undefined;
    }
    if (fileOperations !== undefined) return { entries: [], fileOperations };
  }

  // A single TextEdit / normalized edit entry or a part-like entry object.
  let hasShape = false;
  try {
    hasShape = Boolean(
      (source.range && typeof source.range === 'object') ||
        (source.start && typeof source.start === 'object' && source.end && typeof source.end === 'object') ||
        typeof source.path === 'string' ||
        source.uri !== undefined ||
        typeof source.newText === 'string' ||
        typeof source.text === 'string'
    );
  } catch (_err) {
    hasShape = false;
  }
  if (hasShape) {
    let fileOperations = [];
    try {
      fileOperations = Array.isArray(source.fileOperations) ? source.fileOperations : [];
    } catch (_err) {
      fileOperations = [];
    }
    return { entries: [source], fileOperations };
  }
  return null;
}

function normalizeChatFileOperation(op) {
  if (!op || typeof op !== 'object' || Array.isArray(op)) return null;
  try {
    if (Array.isArray(op._uriSchemes)) {
      for (const scheme of op._uriSchemes) {
        if (typeof scheme !== 'string' || scheme.toLowerCase() !== 'file') return null;
      }
    }
  } catch (_err) {
    return null;
  }
  const kind = op.kind;
  if (kind === 'create') {
    const path = chatPathFromValue(op.path);
    if (!chatPathWithinLimit(path)) return null;
    return {
      kind: 'create',
      path,
      overwrite: Boolean(op.overwrite),
      ignoreIfExists: Boolean(op.ignoreIfExists),
    };
  }
  if (kind === 'delete') {
    const path = chatPathFromValue(op.path);
    if (!chatPathWithinLimit(path)) return null;
    return {
      kind: 'delete',
      path,
      recursive: Boolean(op.recursive),
      ignoreIfNotExists: Boolean(op.ignoreIfNotExists),
    };
  }
  if (kind === 'rename') {
    const oldPath = chatPathFromValue(op.oldPath);
    const newPath = chatPathFromValue(op.newPath);
    if (!chatPathWithinLimit(oldPath) || !chatPathWithinLimit(newPath)) return null;
    return {
      kind: 'rename',
      oldPath,
      newPath,
      overwrite: Boolean(op.overwrite),
      ignoreIfExists: Boolean(op.ignoreIfExists),
    };
  }
  return null;
}

function normalizeChatEditPart(source, defaultPath) {
  const unpacked = unpackChatEditSource(source);
  if (!unpacked) return null;
  const rawEntries = unpacked.entries;
  const rawFileOperations = unpacked.fileOperations;
  if (!Array.isArray(rawEntries) || !Array.isArray(rawFileOperations)) return null;
  if (rawEntries.length > MAX_CHAT_PART_EDITS || rawFileOperations.length > MAX_CHAT_PART_FILE_OPS) {
    return null;
  }
  if (defaultPath !== undefined && !chatPathWithinLimit(defaultPath)) return null;

  const edits = [];
  let textBytes = 0;
  for (const entry of rawEntries) {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) return null;
    let path;
    let hasPath = false;
    try {
      if (entry.path !== undefined && entry.path !== null) {
        path = chatPathFromValue(entry.path);
        hasPath = true;
      } else if (entry.uri !== undefined && entry.uri !== null) {
        path = chatPathFromValue(entry.uri);
        hasPath = true;
      }
    } catch (_err) {
      return null;
    }
    if (!hasPath) path = defaultPath;
    if (!chatPathWithinLimit(path)) return null;

    let startValue;
    let endValue;
    try {
      if (entry.range !== undefined) {
        if (!entry.range || typeof entry.range !== 'object' || Array.isArray(entry.range)) {
          return null;
        }
        startValue = entry.range.start;
        endValue = entry.range.end;
      } else {
        startValue = entry.start;
        endValue = entry.end;
      }
    } catch (_err) {
      return null;
    }
    const range = chatEditRange(startValue, endValue);
    if (!range) return null;

    let text;
    try {
      if (typeof entry.text === 'string') text = entry.text;
      else if (typeof entry.newText === 'string') text = entry.newText;
      else return null;
    } catch (_err) {
      return null;
    }
    textBytes += chatStringBytes(text);
    if (textBytes > MAX_CHAT_PART_EDIT_TEXT_BYTES) return null;
    edits.push({ path, start: range.start, end: range.end, text });
  }

  const fileOperations = [];
  for (const rawOp of rawFileOperations) {
    let operation;
    try {
      operation = normalizeChatFileOperation(rawOp);
    } catch (_err) {
      operation = null;
    }
    if (!operation) return null;
    fileOperations.push(operation);
  }
  return { edits, fileOperations };
}

function cloneStoredChatEditPart(part) {
  const copy = {
    kind: part.kind,
    edits: Array.isArray(part.edits)
      ? part.edits.map((entry) => ({
          path: entry && entry.path,
          start: entry && entry.start ? { ...entry.start } : { line: 0, character: 0 },
          end: entry && entry.end ? { ...entry.end } : { line: 0, character: 0 },
          text: entry && typeof entry.text === 'string' ? entry.text : '',
        }))
      : [],
  };
  if (part.kind === 'textEdit' && typeof part.uri === 'string') copy.uri = part.uri;
  if (part.isDone === true) copy.isDone = true;
  if (Array.isArray(part.fileOperations) && part.fileOperations.length) {
    copy.fileOperations = part.fileOperations.map((op) => ({ ...op }));
  }
  return copy;
}

function applyStoredChatPartToWorkspaceEdit(vscodeApi, part) {
  const edit = new vscodeApi.WorkspaceEdit();
  const edits = Array.isArray(part.edits) ? part.edits : [];
  for (const entry of edits) {
    if (!entry || typeof entry !== 'object' || typeof entry.path !== 'string' || !entry.path) continue;
    const start = entry.start && typeof entry.start === 'object' ? entry.start : {};
    const end = entry.end && typeof entry.end === 'object' ? entry.end : {};
    const range = new vscodeApi.Range(
      Number(start.line) || 0,
      Number(start.character) || 0,
      Number(end.line) || 0,
      Number(end.character) || 0
    );
    edit.replace(
      vscodeApi.Uri.file(entry.path),
      range,
      entry.text === undefined || entry.text === null ? '' : String(entry.text)
    );
  }
  const fileOperations = Array.isArray(part.fileOperations) ? part.fileOperations : [];
  for (const op of fileOperations) {
    if (!op || typeof op !== 'object') continue;
    if (op.kind === 'create' && typeof op.path === 'string') {
      edit.createFile(vscodeApi.Uri.file(op.path), {
        overwrite: !!op.overwrite,
        ignoreIfExists: !!op.ignoreIfExists,
      });
    } else if (op.kind === 'delete' && typeof op.path === 'string') {
      edit.deleteFile(vscodeApi.Uri.file(op.path), {
        recursive: !!op.recursive,
        ignoreIfNotExists: !!op.ignoreIfNotExists,
      });
    } else if (
      op.kind === 'rename' &&
      typeof op.oldPath === 'string' &&
      typeof op.newPath === 'string'
    ) {
      edit.renameFile(vscodeApi.Uri.file(op.oldPath), vscodeApi.Uri.file(op.newPath), {
        overwrite: !!op.overwrite,
        ignoreIfExists: !!op.ignoreIfExists,
      });
    }
  }
  return edit;
}

function chatTextEditPartForHistory(vscodeApi, part) {
  const storedEdits = Array.isArray(part.edits) ? part.edits : [];
  const uriText = typeof part.uri === 'string' ? part.uri : '';
  const firstPath =
    storedEdits.length > 0 && storedEdits[0] && typeof storedEdits[0].path === 'string'
      ? storedEdits[0].path
      : '';
  let uri = uriText;
  if (vscodeApi.Uri) {
    if (uriText) {
      try {
        uri = vscodeApi.Uri.parse(uriText);
      } catch (_err) {
        uri = uriText;
      }
    } else if (firstPath) {
      uri = vscodeApi.Uri.file(firstPath);
    }
  }
  const hasFileOperations =
    Array.isArray(part.fileOperations) && part.fileOperations.length > 0;
  let uriPath = '';
  if (uriText && vscodeApi.Uri) {
    try {
      const parsed = vscodeApi.Uri.parse(uriText);
      uriPath = parsed && typeof parsed.fsPath === 'string' ? parsed.fsPath : '';
    } catch (_err) {
      uriPath = '';
    }
  }
  const editPaths = new Set();
  for (const entry of storedEdits) {
    if (entry && typeof entry === 'object' && typeof entry.path === 'string') {
      editPaths.add(entry.path);
    }
  }
  const needsWorkspaceEdit =
    hasFileOperations ||
    editPaths.size > 1 ||
    (editPaths.size === 1 && uriPath !== '' && !editPaths.has(uriPath));
  if (needsWorkspaceEdit && typeof vscodeApi.WorkspaceEdit === 'function') {
    const edit = applyStoredChatPartToWorkspaceEdit(vscodeApi, part);
    return new vscodeApi.ChatResponseTextEditPart(uri, edit);
  }
  const edits = [];
  for (const entry of storedEdits) {
    if (!entry || typeof entry !== 'object') continue;
    const start = entry.start && typeof entry.start === 'object' ? entry.start : {};
    const end = entry.end && typeof entry.end === 'object' ? entry.end : {};
    const text = entry.text === undefined || entry.text === null ? '' : String(entry.text);
    if (typeof vscodeApi.TextEdit === 'function' && typeof vscodeApi.Range === 'function') {
      const range = new vscodeApi.Range(
        Number(start.line) || 0,
        Number(start.character) || 0,
        Number(end.line) || 0,
        Number(end.character) || 0
      );
      edits.push(new vscodeApi.TextEdit(range, text));
    } else {
      edits.push({
        range: {
          start: { line: Number(start.line) || 0, character: Number(start.character) || 0 },
          end: { line: Number(end.line) || 0, character: Number(end.character) || 0 },
        },
        newText: text,
      });
    }
  }
  return new vscodeApi.ChatResponseTextEditPart(uri, edits);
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

function disposeCancellationTokenSource(source, cancel) {
  if (!source || typeof source !== 'object') return;
  try {
    if (cancel && typeof source.cancel === 'function') source.cancel();
  } catch (_err) {
    // ignore
  }
  try {
    if (typeof source.dispose === 'function') source.dispose();
  } catch (_err) {
    // ignore
  }
}

function finishChatRequest(requestId, reqState, payload) {
  if (!reqState || reqState.done) return;
  reqState.done = true;
  state.chatRequests.delete(requestId);
  const cancelSources = Boolean(payload && payload.cancelled);
  disposeCancellationTokenSource(reqState.source, cancelSources);
  disposeCancellationTokenSource(reqState.followupSource, cancelSources);
  reqState.source = null;
  reqState.followupSource = null;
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
      } else if (part.kind === 'textEdit') {
        if (typeof vscode.ChatResponseTextEditPart === 'function') {
          parts.push(chatTextEditPartForHistory(vscode, part));
        } else {
          parts.push(cloneStoredChatEditPart(part));
        }
      } else if (part.kind === 'workspaceEdit') {
        if (
          typeof vscode.ChatResponseWorkspaceEditPart === 'function' &&
          typeof vscode.WorkspaceEdit === 'function'
        ) {
          const workspaceEdit = applyStoredChatPartToWorkspaceEdit(vscode, part);
          parts.push(new vscode.ChatResponseWorkspaceEditPart(workspaceEdit));
        } else {
          parts.push(cloneStoredChatEditPart(part));
        }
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
    progress(value, task) {
      const text = value === undefined || value === null ? '' : String(value);
      emitPart({ kind: 'progress', text }, false);
      if (typeof task === 'function') {
        const reporter = {
          report(item) {
            if (!item || typeof item !== 'object') return;
            if (vscode && typeof vscode.ChatResponseWarningPart === 'function' && item instanceof vscode.ChatResponseWarningPart) {
              stream.warning(item.value);
            } else if (vscode && typeof vscode.ChatResponseReferencePart === 'function' && item instanceof vscode.ChatResponseReferencePart) {
              stream.reference(item.value, item.iconPath);
            }
          },
        };
        return Promise.resolve()
          .then(() => task(reporter))
          .then((result) => {
            if (typeof result === 'string' && result) {
              emitPart({ kind: 'progress', text: result }, false);
            }
            return result;
          })
          .catch((err) => {
            log(`chat progress task failed: ${err && err.stack ? err.stack : err}`);
          });
      }
    },
    thinkingProgress(delta) {
      if (!delta || typeof delta !== 'object') return;
      const value = delta.text !== undefined ? delta.text : delta.value;
      const text = Array.isArray(value) ? value.join('') : typeof value === 'string' ? value : '';
      if (!text) return;
      emitPart({ kind: 'progress', text }, false);
    },
    reference(value, iconPath) {
      const info = chatUriInfo(value);
      const part = { kind: 'reference', text: info.text };
      if (info.uri) part.uri = info.uri;
      if (info.args.length) part.args = info.args;
      void iconPath;
      emitPart(part, false);
    },
    reference2(value, iconPath, options) {
      stream.reference(value, iconPath);
      void options;
    },
    codeCitation(value, license, snippet) {
      stream.reference(value);
      void license;
      void snippet;
    },
    textEdit(uri, edits) {
      if (edits === true) return; // isDone marker only: no empty edit card.
      const defaultPath = chatPathFromValue(uri);
      if (!chatPathWithinLimit(defaultPath)) return;
      const normalized = normalizeChatEditPart(edits, defaultPath);
      if (!normalized) return;
      if (normalized.edits.length === 0 && normalized.fileOperations.length === 0) return;
      let uriText;
      try {
        uriText = pathToFileURL(defaultPath).href;
      } catch (_err) {
        return;
      }
      if (chatStringBytes(uriText) > MAX_CHAT_PART_EDIT_URI_BYTES) return;
      const part = { kind: 'textEdit', uri: uriText, edits: normalized.edits };
      if (normalized.fileOperations.length) part.fileOperations = normalized.fileOperations;
      emitPart(part, true);
    },
    notebookEdit(uri, edits) {
      // Notebook edits are not file text edits; keep the lightweight fallback
      // progress indicator instead of emitting a file edit part.
      const target = chatUriInfo(uri);
      void edits;
      emitPart({ kind: 'progress', text: `Editing ${target.text}` }, false);
    },
    workspaceEdit(edits) {
      const normalized = normalizeChatEditPart(edits, undefined);
      if (!normalized) return;
      if (normalized.edits.length === 0 && normalized.fileOperations.length === 0) return;
      const part = { kind: 'workspaceEdit', edits: normalized.edits };
      if (normalized.fileOperations.length) part.fileOperations = normalized.fileOperations;
      emitPart(part, true);
    },
    markdownWithVulnerabilities(value, vulnerabilities) {
      stream.markdown(value);
      void vulnerabilities;
    },
    codeblockUri(uri, isEdit, undoStopId) {
      void uri;
      void isEdit;
      void undoStopId;
    },
    confirmation(title, message, data, buttons) {
      void title;
      void message;
      void data;
      void buttons;
    },
    warning(value) {
      const text =
        value && typeof value === 'object' && value.value !== undefined
          ? String(value.value)
          : value === undefined || value === null
            ? ''
            : String(value);
      if (text) emitPart({ kind: 'progress', text }, false);
    },
    info(value) {
      stream.warning(value);
    },
    beginToolInvocation(toolName, toolCallId, streamData) {
      void toolName;
      void toolCallId;
      void streamData;
    },
    updateToolInvocation(toolCallId, streamData) {
      void toolCallId;
      void streamData;
    },
    questionCarousel(questions, allowSkip) {
      void questions;
      void allowSkip;
      return Promise.resolve(undefined);
    },
    clearToPreviousToolInvocation(reason) {
      void reason;
    },
    usage(usage) {
      void usage;
    },
    externalEdit(uris, callback) {
      const part =
        vscode && typeof vscode.ChatResponseExternalEditPart === 'function'
          ? new vscode.ChatResponseExternalEditPart(Array.isArray(uris) ? uris : [uris], callback)
          : { uris: Array.isArray(uris) ? uris : [uris], callback, applied: Promise.resolve(undefined) };
      emitPart({ kind: 'externalEdit', text: 'External edit requested' }, false);
      return part.applied;
    },
    push(part) {
      if (!part || typeof part !== 'object') return;
      const is = (name) => vscode && typeof vscode[name] === 'function' && part instanceof vscode[name];
      if (is('ChatResponseMarkdownPart')) {
        stream.markdown(part.value);
      } else if (is('ChatResponseMarkdownWithVulnerabilitiesPart')) {
        stream.markdownWithVulnerabilities(part.value, part.vulnerabilities);
      } else if (is('ChatResponseAnchorPart')) {
        stream.anchor(part.value !== undefined ? part.value : part.value2, part.title);
      } else if (is('ChatResponseCommandButtonPart')) {
        stream.button(part.value);
      } else if (is('ChatResponseFileTreePart')) {
        stream.filetree(part.value, part.baseUri);
      } else if (is('ChatResponseProgressPart2')) {
        stream.progress(part.value, part.task);
      } else if (is('ChatResponseProgressPart')) {
        stream.progress(part.value);
      } else if (is('ChatResponseThinkingProgressPart')) {
        stream.thinkingProgress({ text: part.value, id: part.id, metadata: part.metadata });
        if (typeof part.task === 'function') {
          Promise.resolve()
            .then(() =>
              part.task({
                report(item) {
                  if (item && typeof item === 'object') stream.thinkingProgress(item);
                },
              })
            )
            .catch((err) => log(`chat thinking task failed: ${err && err.stack ? err.stack : err}`));
        }
      } else if (is('ChatResponseReferencePart')) {
        stream.reference(part.value, part.iconPath);
        void part.options;
      } else if (is('ChatResponseCodeCitationPart')) {
        stream.codeCitation(part.value, part.license, part.snippet);
      } else if (is('ChatResponseCodeblockUriPart')) {
        stream.codeblockUri(part.value, part.isEdit, part.undoStopId);
      } else if (is('ChatResponseWarningPart')) {
        stream.warning(part.value);
      } else if (is('ChatResponseInfoPart')) {
        stream.info(part.value);
      } else if (is('ChatResponseTextEditPart')) {
        stream.textEdit(part.uri, part._workspaceEdit !== undefined ? part._workspaceEdit : part.edits);
      } else if (is('ChatResponseNotebookEditPart')) {
        stream.notebookEdit(part.uri, part.edits);
      } else if (is('ChatResponseWorkspaceEditPart')) {
        stream.workspaceEdit(part.edit !== undefined ? part.edit : part.edits);
      } else if (is('ChatResponseConfirmationPart')) {
        stream.confirmation(part.title, part.message, part.data, part.buttons);
      } else if (is('ChatResponseQuestionCarouselPart')) {
        return stream.questionCarousel(part.questions, part.allowSkip);
      } else if (is('ChatResponseMovePart')) {
        stream.progress('Moved');
      } else if (is('ChatResponseExtensionsPart')) {
        stream.progress('Recommended extensions');
      } else if (is('ChatResponseExternalEditPart')) {
        return stream.externalEdit(part.uris, part.callback);
      } else if (is('ChatResponsePullRequestPart')) {
        if (part.command) stream.button(part.command);
      } else if (is('ChatResponseMultiDiffPart')) {
        stream.progress(part.title || 'Changes');
      } else if (is('ChatResponseAutoModeResolutionPart')) {
        if (part.resolvedModel && part.resolvedModel.name) {
          stream.progress(`Model: ${part.resolvedModel.name}`);
        }
      } else if (is('ChatResponseVoiceProgressPart')) {
        // Voice narration is not rendered in the text chat transcript.
      } else if (typeof part.kind === 'string') {
        if (part.kind === 'markdown') stream.markdown(part.value !== undefined ? part.value : part.text);
        else if (part.kind === 'anchor') stream.anchor(part.value || part.uri, part.title);
        else if (part.kind === 'button') stream.button(part.value || { command: part.command, title: part.text, arguments: part.args });
        else if (part.kind === 'filetree') stream.filetree(part.value, part.baseUri);
        else if (part.kind === 'progress') stream.progress(part.text !== undefined ? part.text : part.value);
        else if (part.kind === 'reference') stream.reference(part.value || part.uri, part.iconPath);
        else if (part.kind === 'textEdit') stream.textEdit(part.uri, part);
        else if (part.kind === 'workspaceEdit') {
          stream.workspaceEdit(part.edit !== undefined ? part.edit : part);
        }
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

async function runChatRequest(requestId, participantId, command, prompt, location, editorContext) {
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
    followupSource: null,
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
  const isEditor = location === 4;
  if (isEditor && !vscode) {
    try {
      ensureVscode();
    } catch (_err) {
      // Leave the shim unavailable; the request still runs with raw values.
    }
  }
  let location2;
  if (isEditor && editorContext) {
    try {
      const shim = vscode || ensureVscode();
      const data =
        shim && typeof shim.__chatRequestEditorData === 'function'
          ? shim.__chatRequestEditorData(editorContext)
          : undefined;
      if (data && typeof data === 'object') {
        location2 = data;
      } else {
        log(`chat request editor context could not be resolved for participant '${participantId}'`);
      }
    } catch (err) {
      log(`chat request editor context failed: ${err && err.stack ? err.stack : err}`);
    }
  }
  const request = {
    prompt,
    command,
    references: [],
    toolReferences: [],
    toolInvocationToken: undefined,
    model,
    location: isEditor
      ? vscode && vscode.ChatLocation
        ? vscode.ChatLocation.Editor
        : 4
      : vscode && vscode.ChatLocation
        ? vscode.ChatLocation.Panel
        : 1,
    location2,
    attempt: 0,
    enableCommandDetection: false,
    isParticipantDetected: false,
    tools: new Map(),
    acceptedConfirmationData: [],
    rejectedConfirmationData: [],
    editedFileEvents: [],
    id: String(requestId),
    sessionId: `bucode-${participantId}`,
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
    let followupSource = null;
    try {
      followupSource =
        vscode && typeof vscode.CancellationTokenSource === 'function'
          ? new vscode.CancellationTokenSource()
          : null;
      reqState.followupSource = followupSource;
      const list = await provider.provideFollowups(
        result,
        context,
        followupSource ? followupSource.token : token
      );
      if (reqState.done || reqState.cancelled || hostShuttingDown) return;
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
      if (!reqState.done && !reqState.cancelled && !hostShuttingDown) {
        log(`chat followup provider failed: ${err && err.stack ? err.stack : err}`);
      }
    } finally {
      if (reqState.followupSource === followupSource) reqState.followupSource = null;
      disposeCancellationTokenSource(followupSource, Boolean(reqState.cancelled || hostShuttingDown));
    }
  }
  if (reqState.done || reqState.cancelled || hostShuttingDown) return;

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
  const rawLocation = Number(msg.location);
  const location = Number.isFinite(rawLocation) && rawLocation === 4 ? 4 : 1;
  const editorContext =
    msg.editorContext && typeof msg.editorContext === 'object' && !Array.isArray(msg.editorContext)
      ? msg.editorContext
      : undefined;
  runChatRequest(requestId, participant, command, prompt, location, editorContext).catch((err) => {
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

function handleChatSeedHistory(msg) {
  const participant = String(
    msg.participant === undefined || msg.participant === null ? '' : msg.participant
  );
  if (!participant) return;
  const incoming = Array.isArray(msg.requests) ? msg.requests : [];
  if (!incoming.length) return;
  const history = chatHistoryFor(participant);
  for (const item of incoming) {
    if (!item || typeof item !== 'object') continue;
    const prompt =
      item.request === undefined || item.request === null ? '' : String(item.request);
    const response =
      item.response === undefined || item.response === null ? '' : String(item.response);
    history.push(chatHistoryTurnFromRequest(prompt, undefined, participant));
    const contentParts = response ? [{ kind: 'markdown', text: response }] : [];
    history.push(
      chatHistoryTurnFromResponse({ contentParts }, undefined, participant, undefined)
    );
  }
  if (history.length > 100) history.splice(0, history.length - 100);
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
  try {
    if (reqState.followupSource && typeof reqState.followupSource.cancel === 'function') {
      reqState.followupSource.cancel();
    }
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
  state.confirmedSettings = sanitizeSettingsObject(msg.settings);
  state.settings = cloneSettings(state.confirmedSettings);
  if (typeof msg.themeKind === 'string' && msg.themeKind) state.themeKind = msg.themeKind;
  state.workbench = msg.workbench === true;
  if (typeof msg.logLevel === 'number') state.envLogLevel = msg.logLevel;
  state.disabledExtensions = new Set(
    (Array.isArray(msg.disabledExtensions) ? msg.disabledExtensions : [])
      .filter((id) => typeof id === 'string')
      .map((id) => id.toLowerCase())
  );

  discoverExtensions();
  publishConfigContextKeys();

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
    icons: ext.icons,
    viewContainers: ext.viewContainers,
    views: ext.views,
    viewWelcomes: ext.viewWelcomes,
    customEditors: ext.customEditors,
    submenus: ext.submenus,
    keybindings: ext.keybindings,
    menus: ext.menus,
    languages: ext.languages,
    grammars: ext.grammars,
    chatParticipants: ext.chatParticipants,
    enabled: ext.enabled,
    failed: ext.failed,
    failedReason: ext.failedReason ?? null,
  }));
  const commands = [];
  for (const ext of state.extensions) {
    for (const contribution of ext.contributions) commands.push(contribution);
  }
  send({ type: 'ready', extensions, commands });

  // Eager activation runs after Ready so a broken startup extension can never
  // delay or prevent discovery/command contributions. Defer it to a macrotask
  // so the Ready line flushes before extension bundles are loaded.
  state.startupActivation = new Promise((resolve) => {
    setImmediate(() => {
      if (hostShuttingDown || state.shuttingDown) {
        resolve([]);
        return;
      }
      activateStartupExtensions().then(resolve, (err) => {
        log(`startup activation error: ${err && err.stack ? err.stack : err}`);
        resolve([]);
      });
    });
  });
  setImmediate(() => {
    activateWorkspaceContainsExtensions().catch((err) =>
      log(`workspaceContains activation error: ${err && err.stack ? err.stack : err}`)
    );
  });
}

function reviveCommandArg(value) {
  if (Array.isArray(value)) return value.map(reviveCommandArg);
  if (!value || typeof value !== 'object') return value;
  if (value.$bucodeTreeItem === true) {
    const viewId = String(value.viewId === undefined || value.viewId === null ? '' : value.viewId);
    const handle = String(value.handle === undefined || value.handle === null ? '' : value.handle);
    const entry = state.treeProviders.get(viewId);
    if (entry && entry.elements.has(handle)) {
      return entry.elements.get(handle);
    }
    return undefined;
  }
  if (value.$bucodeUri === true) {
    const components = {};
    for (const key of Object.keys(value)) {
      if (key === '$bucodeUri' || isUnsafeKey(key)) continue;
      defineSafeKey(components, key, value[key]);
    }
    const shim = ensureVscode();
    if (shim && shim.Uri && typeof shim.Uri.from === 'function') {
      try {
        return shim.Uri.from(components);
      } catch (_err) {
        // Fall through to a plain shape when the URI cannot be constructed.
      }
    }
    return components;
  }
  const out = {};
  for (const key of Object.keys(value)) {
    if (isUnsafeKey(key)) continue;
    defineSafeKey(out, key, reviveCommandArg(value[key]));
  }
  return out;
}

function handleExecuteCommand(msg) {
  const requestId = msg.id;
  const command = String(msg.command === undefined || msg.command === null ? '' : msg.command);
  const args = (Array.isArray(msg.args) ? msg.args : []).map(reviveCommandArg);
  const builtin = runBuiltinCommand(command, args);
  if (builtin) {
    const event = { type: 'commandResult', requestId, ok: true };
    if (builtin.result !== undefined) {
      const safeResult = sanitizeJsonValue(builtin.result, new Set(), 0);
      if (safeResult !== undefined) event.result = safeResult;
    }
    send(event);
    return;
  }
  resolveCommand(command)
    .then(async (entry) => {
      const result = await entry.handler(...args);
      const event = { type: 'commandResult', requestId, ok: true };
      if (result !== undefined) {
        const safeResult = sanitizeJsonValue(result, new Set(), 0);
        if (safeResult !== undefined) event.result = safeResult;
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

const documentDispatchQueue = [];
let documentDispatchRunning = false;

function activationBarrier(events) {
  return new Promise((resolve) => afterActivation(events, resolve));
}

async function drainDocumentDispatchQueue() {
  if (documentDispatchRunning) return;
  documentDispatchRunning = true;
  let head = 0;
  try {
    while (head < documentDispatchQueue.length && !hostShuttingDown) {
      const item = documentDispatchQueue[head];
      documentDispatchQueue[head] = undefined;
      head++;
      try {
        const result = item.callback();
        if (result && typeof result.then === 'function') await result;
      } catch (err) {
        log(`document event '${item.label}' dispatch failed: ${err && err.stack ? err.stack : err}`);
      }
    }
  } finally {
    documentDispatchRunning = false;
    if (hostShuttingDown) {
      documentDispatchQueue.length = 0;
    } else {
      if (head > 0) {
        if (head >= documentDispatchQueue.length) documentDispatchQueue.length = 0;
        else documentDispatchQueue.splice(0, head);
      }
      if (documentDispatchQueue.length > 0) {
        drainDocumentDispatchQueue();
      }
    }
  }
}

function enqueueDocumentDispatch(label, callback) {
  if (hostShuttingDown) return;
  documentDispatchQueue.push({ label, callback });
  if (!documentDispatchRunning) drainDocumentDispatchQueue();
}

function handleDidOpen(msg) {
  const doc = putDocument(msg.path, msg.languageId, msg.text, msg.version);
  const key = keyFor(msg.path);
  // Capture up-front so a later setActiveEditor queued before this dispatch
  // cannot make the open emit a duplicate active-editor notification.
  const wasActive = state.activeKey === key;
  enqueueDocumentDispatch('didOpen', async () => {
    await activationBarrier([`onLanguage:${doc.languageId}`]);
    if (hostShuttingDown) return;
    const latest = state.documents.get(key) || doc;
    bridge.dispatch.documentOpened(snapshotOf(latest), latest._lineStarts);
    if (wasActive && state.activeKey === key) {
      bridge.dispatch.activeEditorChanged(getActiveSnapshot());
    }
  });
}

function handleDidChange(msg) {
  const doc = putDocument(msg.path, undefined, msg.text, msg.version);
  const key = keyFor(msg.path);
  enqueueDocumentDispatch('didChange', () => {
    if (hostShuttingDown) return;
    const latest = state.documents.get(key) || doc;
    bridge.dispatch.documentChanged(snapshotOf(latest), latest._lineStarts);
  });
}

function computeDocumentLineStarts(text) {
  const starts = [0];
  const length = text.length;
  if (length === 0) return starts;
  // Scanning by native indexOf avoids a per-code-unit JS loop in this
  // per-keystroke path; the \r pre-check keeps the LF-only case to one
  // forward pass without a second full suffix scan for \r.
  if (text.indexOf('\r') === -1) {
    let lf = text.indexOf('\n');
    while (lf !== -1) {
      starts.push(lf + 1);
      lf = text.indexOf('\n', lf + 1);
    }
    return starts;
  }
  let lf = text.indexOf('\n');
  let cr = text.indexOf('\r');
  while (lf !== -1 || cr !== -1) {
    if (cr !== -1 && (lf === -1 || cr < lf)) {
      let next = cr + 1;
      if (next < length && text.startsWith('\n', next)) {
        next++;
        lf = text.indexOf('\n', next);
      }
      starts.push(next);
      cr = text.indexOf('\r', next);
    } else {
      const next = lf + 1;
      starts.push(next);
      lf = text.indexOf('\n', next);
    }
  }
  return starts;
}

function lineIndexAtOffset(lineStarts, offset) {
  let low = 0;
  let high = lineStarts.length - 1;
  while (low < high) {
    const mid = (low + high + 1) >> 1;
    if (lineStarts[mid] <= offset) low = mid;
    else high = mid - 1;
  }
  return low;
}

// Updates a cached line-start array after replacing oldText[startOffset..endOffset)
// with `insert`. The edit-touched lines are re-derived from `insert` and the old
// break immediately before/after the range; untouched suffix starts are shifted
// by the length delta. Returns null when the edit splits a CRLF pair, in which
// case the caller falls back to a full scan.
function updateDocumentLineStarts(oldStarts, oldText, startOffset, endOffset, insert) {
  const oldLength = oldText.length;
  if (
    (startOffset > 0 &&
      startOffset < oldLength &&
      oldText.startsWith('\r', startOffset - 1) &&
      oldText.startsWith('\n', startOffset)) ||
    (endOffset > 0 &&
      endOffset < oldLength &&
      oldText.startsWith('\r', endOffset - 1) &&
      oldText.startsWith('\n', endOffset))
  ) {
    return null;
  }
  const startLine = lineIndexAtOffset(oldStarts, startOffset);
  const base = oldStarts[startLine];
  const suffixLine = lineIndexAtOffset(oldStarts, endOffset) + 1;
  const insertLength = insert.length;
  const delta = insertLength - (endOffset - startOffset);
  const charAfterReplace =
    endOffset < oldLength && oldText.startsWith('\n', endOffset) ? 10 : -1;
  const dropBase =
    startOffset === base &&
    base > 0 &&
    oldText.startsWith('\r', base - 1) &&
    (insertLength > 0 ? insert.charCodeAt(0) === 10 : charAfterReplace === 10);
  let insertBreaks = 0;
  for (let i = 0; i < insertLength; i++) {
    const code = insert.charCodeAt(i);
    if (code === 13) {
      if (i + 1 < insertLength) {
        if (insert.charCodeAt(i + 1) === 10) i++;
        insertBreaks++;
      } else if (charAfterReplace !== 10) {
        insertBreaks++;
      }
    } else if (code === 10) {
      insertBreaks++;
    }
  }
  const prefixCount = startLine + 1 - (dropBase ? 1 : 0);
  const suffixCount = oldStarts.length - suffixLine;
  const starts = new Array(prefixCount + insertBreaks + suffixCount);
  let write = 0;
  for (let i = 0; i < prefixCount; i++) starts[write++] = oldStarts[i];
  for (let i = 0; i < insertLength; i++) {
    const code = insert.charCodeAt(i);
    if (code === 13) {
      if (i + 1 < insertLength) {
        if (insert.charCodeAt(i + 1) === 10) i++;
        starts[write++] = startOffset + i + 1;
      } else if (charAfterReplace !== 10) {
        starts[write++] = startOffset + i + 1;
      }
    } else if (code === 10) {
      starts[write++] = startOffset + i + 1;
    }
  }
  for (let i = suffixLine; i < oldStarts.length; i++) {
    starts[write++] = oldStarts[i] + delta;
  }
  return starts;
}

function documentLineContentEnd(text, lineStarts, line) {
  const start = lineStarts[line];
  const next = line + 1 < lineStarts.length ? lineStarts[line + 1] : text.length;
  let end = next;
  if (end > start && text.startsWith('\n', end - 1)) {
    end -= 1;
    if (end > start && text.startsWith('\r', end - 1)) end -= 1;
  } else if (end > start && text.startsWith('\r', end - 1)) {
    end -= 1;
  }
  return end;
}

function normalizeDocumentPosition(value) {
  if (!value || typeof value !== 'object') return null;
  const line = value.line;
  const character = value.character;
  if (typeof line !== 'number' || !Number.isFinite(line) || line < 0) return null;
  if (typeof character !== 'number' || !Number.isFinite(character) || character < 0) return null;
  return { line: Math.trunc(line), character: Math.trunc(character) };
}

function offsetAtTextPosition(text, position, lineStarts) {
  const starts = lineStarts || computeDocumentLineStarts(text);
  if (position.line >= starts.length) return text.length;
  const start = starts[position.line];
  const end = documentLineContentEnd(text, starts, position.line);
  return Math.min(start + position.character, end);
}

function positionAtTextOffset(text, offset, lineStarts) {
  const starts = lineStarts || computeDocumentLineStarts(text);
  const clamped = Math.max(0, Math.min(offset, text.length));
  let low = 0;
  let high = starts.length - 1;
  while (low < high) {
    const mid = (low + high + 1) >> 1;
    if (starts[mid] <= clamped) low = mid;
    else high = mid - 1;
  }
  const start = starts[low];
  const end = documentLineContentEnd(text, starts, low);
  return { line: low, character: Math.max(0, Math.min(clamped - start, end - start)) };
}

function handleDidChangeIncremental(msg) {
  const key = keyFor(msg.path);
  const existing = state.documents.get(key);
  if (!existing) {
    log(`ignoring incremental change for unknown document: ${key}`);
    return;
  }
  let text = existing.text;
  const changes = Array.isArray(msg.changes) ? msg.changes : [];
  const applied = [];
  let lineStarts = existing._lineStarts || null;
  for (let index = 0; index < changes.length; index++) {
    const change = changes[index];
    if (!change || typeof change !== 'object') {
      log(`ignoring invalid incremental change #${index} for ${key}`);
      continue;
    }
    const startPosition = normalizeDocumentPosition(change.start);
    const endPosition = normalizeDocumentPosition(change.end);
    if (!startPosition || !endPosition) {
      log(`ignoring incremental change #${index} with invalid positions for ${key}`);
      continue;
    }
    if (lineStarts === null) lineStarts = computeDocumentLineStarts(text);
    const startOffset = offsetAtTextPosition(text, startPosition, lineStarts);
    const endOffset = offsetAtTextPosition(text, endPosition, lineStarts);
    if (startOffset > endOffset) {
      log(`ignoring incremental change #${index} with inverted range for ${key}`);
      continue;
    }
    const startClamped = positionAtTextOffset(text, startOffset, lineStarts);
    const endClamped = positionAtTextOffset(text, endOffset, lineStarts);
    const insert = change.text === undefined || change.text === null ? '' : String(change.text);
    applied.push({
      range: {
        start: { line: startClamped.line, character: startClamped.character },
        end: { line: endClamped.line, character: endClamped.character },
      },
      text: insert,
      rangeOffset: startOffset,
      rangeLength: endOffset - startOffset,
    });
    if (startOffset !== endOffset || insert.length > 0) {
      const oldText = text;
      text = text.slice(0, startOffset) + insert + text.slice(endOffset);
      lineStarts = updateDocumentLineStarts(lineStarts, oldText, startOffset, endOffset, insert);
    }
  }
  const doc = putDocument(msg.path, undefined, text, msg.version);
  if (lineStarts) doc._lineStarts = lineStarts;
  enqueueDocumentDispatch('didChangeIncremental', () => {
    if (hostShuttingDown) return;
    const latest = state.documents.get(key);
    let snapshot;
    if (!latest) {
      snapshot = snapshotOf(doc, applied);
    } else {
      snapshot = snapshotOf(latest);
      if (latest.version === doc.version && latest.text === doc.text) {
        snapshot.contentChanges = applied;
      }
    }
    if (!snapshot) return;
    // The cached line starts match whichever document supplied `snapshot`;
    // absent/invalid caches are undefined so the shim computes its own.
    bridge.dispatch.documentChanged(snapshot, latest ? latest._lineStarts : doc._lineStarts);
  });
}

function handleDidSave(msg) {
  const key = keyFor(msg.path);
  const existing = state.documents.get(key);
  const fallback = existing
    ? snapshotOf(existing)
    : { path: msg.path, languageId: 'plaintext', version: 1, text: '' };
  enqueueDocumentDispatch('didSave', () => {
    if (hostShuttingDown) return;
    const latest = state.documents.get(key);
    bridge.dispatch.documentSaved(latest ? snapshotOf(latest) : fallback);
  });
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
  enqueueDocumentDispatch('didClose', () => {
    if (hostShuttingDown) return;
    bridge.dispatch.documentClosed(snapshot);
  });
}

function handleSetActiveEditor(msg) {
  const editor = msg.editor;
  if (!editor || !editor.path) {
    state.activeKey = null;
    enqueueDocumentDispatch('setActiveEditor', () => {
      if (hostShuttingDown) return;
      bridge.dispatch.activeEditorChanged(getActiveSnapshot());
    });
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
  const activeDoc = state.documents.get(key) || doc;
  const activationLanguage = activeDoc.languageId;
  const needsActivation = !wasActive || !existing || existing.languageId !== activationLanguage;
  const emitActiveEditor = () => {
    if (hostShuttingDown) return;
    const activeSnapshot = getActiveSnapshot();
    if (!activeSnapshot) {
      bridge.dispatch.activeEditorChanged(null);
      return;
    }
    if (!wasActive) {
      bridge.dispatch.activeEditorChanged(activeSnapshot);
      if (activeSnapshot.selection) bridge.dispatch.selectionChanged(activeSnapshot);
    } else if (selectionChanged) {
      bridge.dispatch.selectionChanged(activeSnapshot);
    } else {
      bridge.dispatch.activeEditorChanged(activeSnapshot);
    }
  };
  if (needsActivation) {
    enqueueDocumentDispatch('setActiveEditor', async () => {
      await activationBarrier([`onLanguage:${activationLanguage}`]);
      emitActiveEditor();
    });
  } else {
    enqueueDocumentDispatch('setActiveEditor', emitActiveEditor);
  }
}

function handleUpdateSettings(msg) {
  state.confirmedSettings = sanitizeSettingsObject(msg.settings);
  state.settingsSnapshotCounter += 1;
  reconcileEffectiveSettings();
}

function handleAckEdit(msg) {
  const id = typeof msg.id === 'number' ? msg.id : Number(msg.id);
  if (!Number.isFinite(id)) return;
  const entry = state.pendingEdits.get(id);
  if (!entry) return;
  entry.resolve(msg.ok !== false);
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
  if (!Number.isFinite(id)) return;
  const entry = state.pendingSettingUpdates.get(id);
  if (!entry) return;
  if (msg.ok === false) {
    const reason =
      msg.error === undefined || msg.error === null || msg.error === ''
        ? 'setting update failed'
        : String(msg.error);
    entry.reject(new Error(reason));
    return;
  }
  entry.resolve();
}

function handleUiResponse(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id);
  if (!Number.isFinite(requestId)) return;
  const entry = state.pendingUi.get(requestId);
  if (!entry) return;
  const raw = msg.value;
  if (entry.legacy) {
    entry.resolve(raw === undefined || raw === null ? undefined : raw);
  } else {
    entry.resolve(raw === undefined ? null : raw);
  }
}

function handleAckTask(msg) {
  const requestId = typeof msg.id === 'number' ? msg.id : Number(msg.id);
  if (!Number.isFinite(requestId)) return;
  const entry = state.pendingTasks.get(requestId);
  if (!entry) return;
  entry.resolve({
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

function settlePendingOnShutdown() {
  for (const entry of Array.from(state.pendingRequests.values())) {
    try {
      if (entry && typeof entry.abort === 'function') entry.abort();
      else if (entry && typeof entry.resolve === 'function') entry.resolve({ ok: false });
    } catch (_err) {
      // Pending settlement is best-effort.
    }
  }
  state.pendingRequests.clear();
  for (const entry of Array.from(state.pendingEdits.values())) {
    try {
      if (entry && typeof entry.resolve === 'function') entry.resolve(false);
    } catch (_err) {
      // ignore
    }
  }
  state.pendingEdits.clear();
  for (const entry of Array.from(state.pendingSettingUpdates.values())) {
    try {
      if (entry && typeof entry.reject === 'function') {
        entry.reject(new Error('extension host shutting down'));
      }
    } catch (_err) {
      // ignore
    }
  }
  state.pendingSettingUpdates.clear();
  for (const entry of Array.from(state.pendingDebug.values())) {
    try {
      if (entry && typeof entry.reject === 'function') {
        entry.reject(new Error('extension host shutting down'));
      }
    } catch (_err) {
      // ignore
    }
  }
  state.pendingDebug.clear();
  for (const entry of Array.from(state.pendingUi.values())) {
    try {
      if (entry && typeof entry.cancel === 'function') entry.cancel();
      else if (entry && typeof entry.resolve === 'function') entry.resolve(entry.cancelValue);
    } catch (_err) {
      // ignore
    }
  }
  state.pendingUi.clear();
  for (const entry of Array.from(state.pendingTasks.values())) {
    try {
      if (entry && typeof entry.resolve === 'function') {
        entry.resolve(entry.shutdownValue || { ok: false, error: 'extension host shutting down' });
      }
    } catch (_err) {
      // ignore
    }
  }
  state.pendingTasks.clear();
  for (const reqState of Array.from(state.chatRequests.values())) {
    if (!reqState) continue;
    reqState.cancelled = true;
    disposeCancellationTokenSource(reqState.source, true);
    disposeCancellationTokenSource(reqState.followupSource, true);
    reqState.source = null;
    reqState.followupSource = null;
  }
  state.chatRequests.clear();
}

function disposeHostResources() {
  for (const ext of Array.from(state.extensions)) {
    const context = ext && ext.context;
    if (!context || !Array.isArray(context.subscriptions)) continue;
    const subscriptions = context.subscriptions.splice(0, context.subscriptions.length);
    for (let index = subscriptions.length - 1; index >= 0; index--) {
      const subscription = subscriptions[index];
      try {
        if (subscription && typeof subscription.dispose === 'function') subscription.dispose();
        else if (typeof subscription === 'function') subscription();
      } catch (err) {
        logShutdownError(`extension subscription dispose failed: ${describeError(err)}`);
      }
    }
  }
  for (const panelId of Array.from(state.webviews.keys())) {
    try {
      disposeWebviewInternal(panelId, false);
    } catch (err) {
      logShutdownError(`webview dispose failed: ${describeError(err)}`);
    }
  }
  for (const entry of Array.from(state.treeProviders.values())) {
    try {
      if (entry && typeof entry.disposeChange === 'function') entry.disposeChange();
    } catch (err) {
      logShutdownError(`tree provider dispose failed: ${describeError(err)}`);
    }
  }
  state.treeProviders.clear();
  for (const viewEntry of Array.from(state.webviewViews.values())) {
    try {
      if (viewEntry && viewEntry.tokenSource && typeof viewEntry.tokenSource.cancel === 'function') {
        viewEntry.tokenSource.cancel();
      }
      if (viewEntry && viewEntry.tokenSource && typeof viewEntry.tokenSource.dispose === 'function') {
        viewEntry.tokenSource.dispose();
      }
    } catch (err) {
      logShutdownError(`webview view dispose failed: ${describeError(err)}`);
    }
  }
  state.webviewViews.clear();
  state.webviewViewProviders.clear();
  state.webviewPanelSerializers.clear();
  state.customEditorProviders.clear();
  state.terminalProfileProviders.clear();
  state.languageProviders.clear();
  state.languageConfigurations.clear();
  state.chatParticipants.clear();
  state.uriHandlerTokens.clear();
  state.fileSystemWatchers.clear();
  state.commands.clear();
  state.failedCommands.clear();
  for (const set of Array.from(state.secretEmitters.values())) {
    for (const emitter of Array.from(set || [])) {
      try {
        if (emitter && typeof emitter.dispose === 'function') emitter.dispose();
      } catch (_err) {
        // ignore
      }
    }
  }
  state.secretEmitters.clear();
  state.documents.clear();
  state.activeKey = null;
}

function finalExit(code) {
  if (exitIssued) return;
  exitIssued = true;
  try {
    process.exit(code || 0);
  } catch (_err) {
    // ignore
  }
}

function shutdown(code) {
  if (shutdownStarted) return;
  shutdownStarted = true;
  hostShuttingDown = true;
  state.shuttingDown = true;
  documentDispatchQueue.length = 0;
  settlePendingOnShutdown();
  (async () => {
    const deactivating = [];
    for (const ext of state.extensions) {
      if (ext && ext.activated) {
        try {
          deactivating.push(deactivateExtension(ext));
        } catch (err) {
          logShutdownError(`deactivate start failed: ${describeError(err)}`);
        }
      }
    }
    if (deactivating.length > 0) {
      let timer = null;
      try {
        await Promise.race([
          Promise.allSettled(deactivating),
          new Promise((resolve) => {
            timer = setTimeout(resolve, 1000);
          }),
        ]);
      } catch (err) {
        logShutdownError(`deactivate failed: ${describeError(err)}`);
      } finally {
        if (timer) clearTimeout(timer);
      }
    }
    try {
      disposeHostResources();
    } catch (err) {
      logShutdownError(`resource dispose failed: ${describeError(err)}`);
    }
    finalExit(code);
  })().catch((err) => {
    logShutdownError(`shutdown failed: ${describeError(err)}`);
    finalExit(code);
  });
}

function handleLine(line) {
  if (hostShuttingDown) return;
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
    if (msg.type !== 'init' && msg.type !== 'shutdown') ensureVscode();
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
      case 'chatSeedHistory':
        handleChatSeedHistory(msg);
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
