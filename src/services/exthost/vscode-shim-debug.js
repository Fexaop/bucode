// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// Lazy-loaded `vscode.debug` API implementation for the extension host shim.
// Kept out of the eager vscode-shim.js bundle so extensions that never touch
// the debug API don't pay its parse/compile cost at host startup.

'use strict';

module.exports = function createDebugShim(core) {
  const {
    bridge,
    CancellationTokenSource,
    DebugAdapterExecutable,
    DebugAdapterServer,
    Disposable,
    EventEmitter,
    Location,
    Position,
    Uri,
    nodeFs,
    nodePath,
    pathOfUriOrPath,
    workspace,
  } = core;

const onDidStartDebugSessionEmitter = new EventEmitter();
const onDidTerminateDebugSessionEmitter = new EventEmitter();
const onDidChangeActiveDebugSessionEmitter = new EventEmitter();
const onDidChangeActiveStackItemEmitter = new EventEmitter();
const onDidReceiveDebugSessionCustomEventEmitter = new EventEmitter();
const onDidChangeBreakpointsEmitter = new EventEmitter();

let activeDebugSession = undefined;
let activeStackItem = undefined;
let activeDebugConsole = undefined;
const debugBreakpoints = new Map(); // stable id -> Breakpoint
let localBreakpointCounter = 0;

const debugConfigProviders = [];
let debugConfigProviderCounter = 0;
const debugTrackerFactories = [];
let debugTrackerFactoryCounter = 0;
const debugAdapterDescriptorFactories = [];
let debugAdapterDescriptorFactoryCounter = 0;
const debugTrackersBySession = new Map(); // session id -> tracker objects
const pendingDebugTrackerMessages = new Map(); // session id -> buffered DAP messages

const DebugConfigurationProviderTriggerKind = { Initial: 1, Dynamic: 2 };

function normalizeDebugPath(pathValue) {
  const str = pathValue === undefined || pathValue === null ? '' : String(pathValue);
  if (!str) return '';
  try {
    return nodeFs.realpathSync(str);
  } catch (_err) {
    return nodePath.normalize(str);
  }
}

function debugBreakpointId(pathValue, line, column) {
  const normalized = normalizeDebugPath(pathValue);
  const lineNumber = Number.isFinite(line) ? Math.max(0, Math.trunc(line)) : 0;
  if (column !== undefined && column !== null && Number.isFinite(column)) {
    return `${normalized}:${lineNumber}:${Math.max(0, Math.trunc(column))}`;
  }
  return `${normalized}:${lineNumber}`;
}

function functionBreakpointId(name) {
  const text = name === undefined || name === null ? '' : String(name);
  return `function:${text}`;
}

function isFunctionBreakpoint(candidate) {
  return (
    candidate instanceof FunctionBreakpoint ||
    (candidate !== null &&
      typeof candidate === 'object' &&
      typeof candidate.functionName === 'string')
  );
}

class DebugSession {
  constructor(id, type, name, configuration, workspaceFolder) {
    this.id = String(id === undefined || id === null ? '' : id);
    this.type = String(type === undefined || type === null ? '' : type);
    this.name = String(name === undefined || name === null ? '' : name);
    this.configuration =
      configuration && typeof configuration === 'object' && !Array.isArray(configuration)
        ? configuration
        : {};
    this.workspaceFolder = workspaceFolder;
  }
}

class DebugThread {
  constructor(session, threadId) {
    this.session = session;
    this.threadId = Number(threadId) || 0;
  }
}

class DebugStackFrame {
  constructor(session, threadId, frameId) {
    this.session = session;
    this.threadId = Number(threadId) || 0;
    this.frameId = Number(frameId) || 0;
  }
}

function applyActiveStackItem(next) {
  const previous = activeStackItem;
  if (previous === next) return;
  if (
    previous &&
    next &&
    previous.constructor === next.constructor &&
    previous.session === next.session &&
    previous.threadId === next.threadId &&
    previous.frameId === next.frameId
  ) {
    return;
  }
  activeStackItem = next;
  onDidChangeActiveStackItemEmitter.fire(next);
}

class DebugConsole {
  constructor(sessionId) {
    this._sessionId = sessionId;
  }
  append(value) {
    const text = value === undefined || value === null ? '' : String(value);
    if (typeof bridge.debugConsoleAppend === 'function') {
      bridge.debugConsoleAppend(this._sessionId, text, false);
    }
  }
  appendLine(value) {
    const text = value === undefined || value === null ? '' : String(value);
    if (typeof bridge.debugConsoleAppend === 'function') {
      bridge.debugConsoleAppend(this._sessionId, text, true);
    }
  }
}

const idleDebugConsole = new DebugConsole(undefined);

class Breakpoint {
  constructor(enabled, condition, hitCondition, logMessage) {
    this.id = `breakpoint-${++localBreakpointCounter}`;
    this.enabled = enabled === undefined ? true : Boolean(enabled);
    this.condition =
      condition === undefined || condition === null ? undefined : String(condition);
    this.hitCondition =
      hitCondition === undefined || hitCondition === null ? undefined : String(hitCondition);
    this.logMessage =
      logMessage === undefined || logMessage === null ? undefined : String(logMessage);
    this.verified = false;
  }
}

class SourceBreakpoint extends Breakpoint {
  constructor(location, enabled, condition, hitCondition, logMessage) {
    super(enabled, condition, hitCondition, logMessage);
    this.location = location;
    const source = sourceBreakpointPathAndLine({ location });
    this.id = debugBreakpointId(source.path, source.line, source.column);
  }
}

class FunctionBreakpoint extends Breakpoint {
  constructor(functionName, enabled, condition, hitCondition) {
    super(enabled, condition, hitCondition, undefined);
    this.functionName =
      functionName === undefined || functionName === null ? '' : String(functionName);
    this.id = functionBreakpointId(this.functionName);
  }
}

function sourceBreakpointPathAndLine(candidate) {
  if (!candidate || typeof candidate !== 'object') {
    return { path: '', line: 0, column: undefined };
  }
  const location = candidate.location || candidate;
  if (location && location.uri) {
    const path = pathOfUriOrPath(location.uri);
    const start = location.range && location.range.start;
    const line = start && Number.isFinite(start.line) ? start.line : 0;
    const character =
      start && Number.isFinite(start.character)
        ? Math.max(0, Math.trunc(start.character))
        : 0;
    return {
      path: String(path || ''),
      line,
      column: character > 0 ? character : undefined,
    };
  }
  const path = pathOfUriOrPath(candidate.path || candidate.uri || '');
  const line = Number.isFinite(candidate.line) ? candidate.line : 0;
  let column;
  if (Number.isFinite(candidate.column)) {
    column = Math.max(0, Math.trunc(candidate.column));
  } else if (Number.isFinite(candidate.character) && candidate.character > 0) {
    column = Math.max(0, Math.trunc(candidate.character));
  }
  return { path: String(path || ''), line, column };
}

function breakpointToWire(bp) {
  if (isFunctionBreakpoint(bp)) {
    const functionName =
      bp.functionName === undefined || bp.functionName === null
        ? ''
        : String(bp.functionName);
    const id =
      typeof bp.id === 'string' && bp.id ? bp.id : functionBreakpointId(functionName);
    const wire = {
      id,
      functionName,
      enabled: bp.enabled !== false,
      verified: Boolean(bp.verified),
    };
    if (bp.condition !== undefined && bp.condition !== null) {
      wire.condition = String(bp.condition);
    }
    if (bp.hitCondition !== undefined && bp.hitCondition !== null) {
      wire.hitCondition = String(bp.hitCondition);
    }
    return wire;
  }
  const { path, line, column } = sourceBreakpointPathAndLine(bp);
  const id =
    typeof bp.id === 'string' && bp.id
      ? bp.id
      : debugBreakpointId(path, line, column);
  const wire = {
    id,
    path,
    line,
    enabled: bp.enabled !== false,
    verified: Boolean(bp.verified),
  };
  if (column !== undefined) wire.column = column;
  if (bp.condition !== undefined && bp.condition !== null) wire.condition = String(bp.condition);
  if (bp.hitCondition !== undefined && bp.hitCondition !== null) {
    wire.hitCondition = String(bp.hitCondition);
  }
  if (bp.logMessage !== undefined && bp.logMessage !== null) {
    wire.logMessage = String(bp.logMessage);
  }
  return wire;
}

function breakpointFromWire(wire, id) {
  if (typeof wire.functionName === 'string') {
    const bp = new FunctionBreakpoint(
      wire.functionName,
      wire.enabled !== false,
      wire.condition === undefined || wire.condition === null
        ? undefined
        : String(wire.condition),
      wire.hitCondition === undefined || wire.hitCondition === null
        ? undefined
        : String(wire.hitCondition)
    );
    bp.id = id;
    bp.verified = Boolean(wire.verified);
    return bp;
  }
  const path = pathOfUriOrPath(wire.path || '');
  const line = Number.isFinite(wire.line) ? Math.max(0, Math.trunc(wire.line)) : 0;
  const column =
    Number.isFinite(wire.column) ? Math.max(0, Math.trunc(wire.column)) : undefined;
  const location = new Location(
    Uri.file(String(path || '')),
    new Position(line, column === undefined ? 0 : column)
  );
  const bp = new SourceBreakpoint(
    location,
    wire.enabled !== false,
    wire.condition === undefined || wire.condition === null ? undefined : String(wire.condition),
    wire.hitCondition === undefined || wire.hitCondition === null
      ? undefined
      : String(wire.hitCondition),
    wire.logMessage === undefined || wire.logMessage === null
      ? undefined
      : String(wire.logMessage)
  );
  bp.id = id;
  bp.verified = Boolean(wire.verified);
  return bp;
}

function enqueueBreakpointsEvent(added, removed, changed) {
  if (added.length === 0 && removed.length === 0 && changed.length === 0) return;
  const event = {
    added: added.slice(),
    removed: removed.slice(),
    changed: changed.slice(),
  };
  queueMicrotask(() => onDidChangeBreakpointsEmitter.fire(event));
}

function applyDebugBreakpoints(snapshot) {
  const list = Array.isArray(snapshot) ? snapshot : [];
  const seen = new Set();
  const added = [];
  const removed = [];
  const changed = [];
  for (const wire of list) {
    if (!wire || typeof wire !== 'object') continue;
    const isFunction = typeof wire.functionName === 'string';
    const source = isFunction ? null : sourceBreakpointPathAndLine(wire);
    const id =
      typeof wire.id === 'string' && wire.id
        ? wire.id
        : isFunction
          ? functionBreakpointId(wire.functionName)
          : debugBreakpointId(
              wire.path !== undefined ? wire.path : source.path,
              source.line,
              wire.column !== undefined ? wire.column : source.column
            );
    if (seen.has(id)) continue;
    seen.add(id);
    const existing = debugBreakpoints.get(id);
    if (!existing) {
      const created = breakpointFromWire(wire, id);
      debugBreakpoints.set(id, created);
      added.push(created);
      continue;
    }
    let diff = false;
    if (isFunction) {
      const functionName = String(wire.functionName);
      if (existing.functionName !== functionName) {
        existing.functionName = functionName;
        diff = true;
      }
    } else {
      const column =
        Number.isFinite(wire.column) ? Math.max(0, Math.trunc(wire.column)) : undefined;
      const loc = existing.location;
      if (loc && loc.range && loc.range.start) {
        const current = loc.range.start.character > 0 ? loc.range.start.character : undefined;
        if (current !== column) {
          const nextColumn = column === undefined ? 0 : column;
          existing.location = new Location(
            loc.uri,
            new Position(loc.range.start.line, nextColumn)
          );
          diff = true;
        }
      }
    }
    const enabled = wire.enabled !== false;
    if (existing.enabled !== enabled) {
      existing.enabled = enabled;
      diff = true;
    }
    const verified = Boolean(wire.verified);
    if (existing.verified !== verified) {
      existing.verified = verified;
      diff = true;
    }
    const condition =
      wire.condition === undefined || wire.condition === null
        ? undefined
        : String(wire.condition);
    if (existing.condition !== condition) {
      existing.condition = condition;
      diff = true;
    }
    const hitCondition =
      wire.hitCondition === undefined || wire.hitCondition === null
        ? undefined
        : String(wire.hitCondition);
    if (existing.hitCondition !== hitCondition) {
      existing.hitCondition = hitCondition;
      diff = true;
    }
    const logMessage =
      wire.logMessage === undefined || wire.logMessage === null
        ? undefined
        : String(wire.logMessage);
    if (existing.logMessage !== logMessage) {
      existing.logMessage = logMessage;
      diff = true;
    }
    if (diff) changed.push(existing);
  }
  for (const [id, bp] of Array.from(debugBreakpoints.entries())) {
    if (seen.has(id)) continue;
    debugBreakpoints.delete(id);
    removed.push(bp);
  }
  enqueueBreakpointsEvent(added, removed, changed);
}

function cloneDebugConfig(value) {
  try {
    return JSON.parse(JSON.stringify(value));
  } catch (_err) {
    return undefined;
  }
}

function folderObjectForPath(folderPath) {
  let root = folderPath ? String(folderPath) : '';
  if (!root && workspace && workspace.rootPath) root = String(workspace.rootPath);
  if (!root) return undefined;
  const folders = workspace && workspace.workspaceFolders;
  if (Array.isArray(folders) && folders.length > 0) {
    const normalized = normalizeDebugPath(root);
    const match = folders.find((folder) => {
      const path = folder && folder.uri ? pathOfUriOrPath(folder.uri) : '';
      return path && normalizeDebugPath(path) === normalized;
    });
    if (match) return match;
    if (!folderPath) return folders[0];
  }
  return {
    uri: Uri.file(root),
    name: nodePath.basename(root),
    index: 0,
  };
}

function stripDebugJsonComments(text) {
  let out = '';
  let i = 0;
  let quote = '';
  let escape = false;
  while (i < text.length) {
    const ch = text[i];
    const next = text[i + 1];
    if (quote) {
      out += ch;
      if (escape) escape = false;
      else if (ch === '\\') escape = true;
      else if (ch === quote) quote = '';
      i++;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      out += ch;
      i++;
      continue;
    }
    if (ch === '/' && next === '/') {
      while (i < text.length && text[i] !== '\n') i++;
      continue;
    }
    if (ch === '/' && next === '*') {
      i += 2;
      while (i < text.length && !(text[i] === '*' && text[i + 1] === '/')) i++;
      i += 2;
      continue;
    }
    out += ch;
    i++;
  }
  return out.replace(/,\s*([}\]])/g, '$1');
}

function findWorkspaceDebugConfiguration(folderPath, name) {
  if (!name) return undefined;
  let root = folderPath ? String(folderPath) : '';
  if (!root && workspace && workspace.rootPath) root = String(workspace.rootPath);
  if (!root) return undefined;
  const candidates = [
    nodePath.join(root, '.vscode', 'launch.json'),
    nodePath.join(root, '.bucode', 'launch.json'),
  ];
  const merged = new Map();
  for (const filePath of candidates) {
    let text;
    try {
      text = nodeFs.readFileSync(filePath, 'utf8');
    } catch (_err) {
      continue;
    }
    try {
      const parsed = JSON.parse(stripDebugJsonComments(text));
      if (parsed && Array.isArray(parsed.configurations)) {
        for (const config of parsed.configurations) {
          if (config && typeof config === 'object' && !Array.isArray(config) && config.name) {
            merged.set(String(config.name), config);
          }
        }
      }
      if (parsed && Array.isArray(parsed.compounds)) {
        for (const compound of parsed.compounds) {
          if (compound && typeof compound === 'object' && !Array.isArray(compound) && compound.name) {
            merged.set(String(compound.name), compound);
          }
        }
      }
    } catch (err) {
      bridge.log(`launch.json parse failed: ${err && err.message ? err.message : err}`);
    }
  }
  const found = merged.get(String(name));
  return found ? cloneDebugConfig(found) : undefined;
}

function activeDebugFilePath() {
  const snapshot = bridge.getActiveSnapshot ? bridge.getActiveSnapshot() : null;
  if (snapshot && snapshot.path) return String(snapshot.path);
  return undefined;
}

function debugVariableValue(name, folderPath, filePath) {
  const base = folderPath ? nodePath.basename(folderPath) : undefined;
  const file = filePath ? String(filePath) : undefined;
  const fileName = file ? nodePath.basename(file) : undefined;
  const ext = file ? nodePath.extname(file) : '';
  switch (name) {
    case 'workspaceFolder':
    case 'workspaceRoot':
      return folderPath || undefined;
    case 'workspaceFolderBasename':
      return base;
    case 'file':
      return file;
    case 'relativeFile': {
      if (!file || !folderPath) return file;
      const rel = nodePath.relative(folderPath, file);
      return rel && !rel.startsWith('..') ? rel : file;
    }
    case 'fileBasename':
      return fileName;
    case 'fileBasenameNoExtension':
      return fileName ? nodePath.basename(fileName, ext) : undefined;
    case 'fileDirname':
      return file ? nodePath.dirname(file) : undefined;
    case 'fileExtname':
      return ext || undefined;
    case 'pathSeparator':
      return nodePath.sep;
    case 'userHome':
      return process.env.HOME || process.env.USERPROFILE || undefined;
    default:
      if (name.startsWith('env:')) {
        const value = process.env[name.slice(4)];
        return value === undefined ? undefined : String(value);
      }
      return undefined;
  }
}

function resolveDebugString(input, folderPath, filePath) {
  if (typeof input !== 'string' || !input.includes('${')) return input;
  let out = '';
  let rest = input;
  while (true) {
    const start = rest.indexOf('${');
    if (start < 0) {
      out += rest;
      break;
    }
    out += rest.slice(0, start);
    const after = rest.slice(start + 2);
    const end = after.indexOf('}');
    if (end < 0) {
      out += rest.slice(start);
      break;
    }
    const name = after.slice(0, end);
    const value = debugVariableValue(name, folderPath, filePath);
    if (value !== undefined) out += String(value);
    else out += rest.slice(start, start + 2 + end + 1);
    rest = after.slice(end + 1);
  }
  return out;
}

function substituteDebugVariablesValue(value, folderPath, filePath) {
  if (typeof value === 'string') return resolveDebugString(value, folderPath, filePath);
  if (Array.isArray(value)) {
    return value.map((item) => substituteDebugVariablesValue(item, folderPath, filePath));
  }
  if (value && typeof value === 'object') {
    const out = {};
    for (const [key, item] of Object.entries(value)) {
      out[key] = substituteDebugVariablesValue(item, folderPath, filePath);
    }
    return out;
  }
  return value;
}

function providersForDebugType(type) {
  return debugConfigProviders
    .filter((entry) => entry.type === '*' || entry.type === String(type))
    .map((entry) => entry.provider);
}

async function resolveDebugConfigurationWithProviders(folderPath, configuration) {
  const effectiveFolder =
    folderPath || (workspace && workspace.rootPath ? String(workspace.rootPath) : undefined);
  const folder = folderObjectForPath(effectiveFolder);
  const token = new CancellationTokenSource().token;
  let config = cloneDebugConfig(configuration);
  if (!config || typeof config !== 'object' || Array.isArray(config)) return undefined;
  const providers = providersForDebugType(config.type === undefined ? '' : config.type);
  for (const provider of providers) {
    if (!provider || typeof provider.resolveDebugConfiguration !== 'function') continue;
    const next = await provider.resolveDebugConfiguration(
      folder,
      cloneDebugConfig(config),
      token
    );
    if (next === undefined || next === null) return undefined;
    if (next && typeof next === 'object' && !Array.isArray(next)) {
      config = cloneDebugConfig(next);
    }
  }
  let substituted = substituteDebugVariablesValue(config, effectiveFolder, activeDebugFilePath());
  for (const provider of providers) {
    if (!provider || typeof provider.resolveDebugConfigurationWithSubstitutedVariables !== 'function') {
      continue;
    }
    const next = await provider.resolveDebugConfigurationWithSubstitutedVariables(
      folder,
      cloneDebugConfig(substituted),
      token
    );
    if (next === undefined || next === null) return undefined;
    if (next && typeof next === 'object' && !Array.isArray(next)) {
      substituted = cloneDebugConfig(next);
    }
  }
  return substituted;
}

async function dispatchDebugResolveConfiguration(msg) {
  const folderPath =
    msg && msg.folder
      ? String(msg.folder)
      : workspace && workspace.rootPath
        ? String(workspace.rootPath)
        : undefined;
  const folder = folderObjectForPath(folderPath);
  const token = new CancellationTokenSource().token;
  let config = cloneDebugConfig(msg ? msg.configuration : undefined);
  if (!config || typeof config !== 'object' || Array.isArray(config)) {
    return config === undefined ? null : config;
  }
  const hook =
    msg && msg.substituted
      ? 'resolveDebugConfigurationWithSubstitutedVariables'
      : 'resolveDebugConfiguration';
  const providers = providersForDebugType(config.type === undefined ? '' : config.type);
  for (const provider of providers) {
    if (!provider || typeof provider[hook] !== 'function') continue;
    const next = await provider[hook](folder, cloneDebugConfig(config), token);
    if (next === undefined || next === null) return null;
    if (next && typeof next === 'object' && !Array.isArray(next)) {
      config = cloneDebugConfig(next);
    }
  }
  return config;
}

async function provideDebugConfigurationsFromProviders(msg) {
  const folderPath = msg && msg.folder ? String(msg.folder) : workspace && workspace.rootPath;
  const folder = folderObjectForPath(folderPath);
  const triggerKind = msg && typeof msg.triggerKind === 'number' ? msg.triggerKind : 1;
  const token = new CancellationTokenSource().token;
  const out = [];
  for (const entry of debugConfigProviders.slice()) {
    if (triggerKind === 1 && entry.triggerKind === 2) continue;
    const provider = entry.provider;
    if (!provider || typeof provider.provideDebugConfigurations !== 'function') continue;
    try {
      const list = await provider.provideDebugConfigurations(folder, token);
      if (Array.isArray(list)) {
        for (const config of list) {
          if (config && typeof config === 'object' && !Array.isArray(config)) {
            out.push(cloneDebugConfig(config));
          }
        }
      }
    } catch (err) {
      bridge.log(`provideDebugConfigurations failed: ${err && err.message ? err.message : err}`);
    }
  }
  return out;
}

function descriptorSessionFromWire(sessionWire) {
  if (!sessionWire || typeof sessionWire !== 'object') return undefined;
  const id = String(sessionWire.id === undefined || sessionWire.id === null ? '' : sessionWire.id);
  const type =
    sessionWire.type !== undefined && sessionWire.type !== null
      ? sessionWire.type
      : sessionWire.debugType;
  let workspaceFolder;
  const root = sessionWire.workspaceFolder;
  const folders = workspace && workspace.workspaceFolders;
  if (root && Array.isArray(folders) && folders.length > 0) {
    const rootNorm = normalizeDebugPath(root);
    workspaceFolder =
      folders.find((folder) => normalizeDebugPath(folder.uri.fsPath) === rootNorm) || folders[0];
  }
  if (!workspaceFolder && root) {
    workspaceFolder = {
      uri: Uri.file(String(root)),
      name: nodePath.basename(String(root)),
      index: 0,
    };
  }
  return new DebugSession(id, type, sessionWire.name, sessionWire.configuration, workspaceFolder);
}

function serializeDescriptorEnv(env) {
  if (!env || typeof env !== 'object' || Array.isArray(env)) return undefined;
  const out = {};
  let hasEntries = false;
  for (const [key, value] of Object.entries(env)) {
    if (value === undefined) continue;
    if (value === null) {
      out[String(key)] = null;
      hasEntries = true;
    } else {
      out[String(key)] = String(value);
      hasEntries = true;
    }
  }
  return hasEntries ? out : undefined;
}

async function resolveDebugAdapterDescriptorRequest(msg) {
  const session = descriptorSessionFromWire(msg && msg.session);
  if (!session) return null;
  let fallback;
  if (msg && msg.executable && typeof msg.executable === 'object') {
    fallback = new DebugAdapterExecutable(
      msg.executable.command,
      msg.executable.args,
      msg.executable.options
    );
  }
  const factories = debugAdapterDescriptorFactories
    .filter((entry) => entry.type === '*' || entry.type === String(session.type))
    .map((entry) => entry.factory);
  for (const factory of factories) {
    if (!factory || typeof factory.createDebugAdapterDescriptor !== 'function') continue;
    let descriptor;
    try {
      descriptor = await factory.createDebugAdapterDescriptor(session, fallback);
    } catch (err) {
      throw new Error(
        `createDebugAdapterDescriptor failed: ${err && err.message ? err.message : err}`
      );
    }
    if (descriptor === undefined || descriptor === null) continue;
    if (
      descriptor instanceof DebugAdapterExecutable ||
      (typeof descriptor === 'object' && typeof descriptor.command === 'string')
    ) {
      const options =
        descriptor.options && typeof descriptor.options === 'object' ? descriptor.options : {};
      let cwd;
      if (options.cwd !== undefined && options.cwd !== null && options.cwd !== '') {
        cwd = pathOfUriOrPath(options.cwd) || String(options.cwd);
      }
      const payload = {
        kind: 'executable',
        command: String(descriptor.command),
        args: Array.isArray(descriptor.args) ? descriptor.args.map((arg) => String(arg)) : [],
      };
      if (cwd) payload.cwd = cwd;
      const env = serializeDescriptorEnv(options.env);
      if (env) payload.env = env;
      return payload;
    }
    if (
      descriptor instanceof DebugAdapterServer ||
      (typeof descriptor === 'object' && typeof descriptor.port === 'number')
    ) {
      return {
        kind: 'server',
        host: descriptor.host === undefined || descriptor.host === null ? undefined : String(descriptor.host),
        port: Number(descriptor.port) || 0,
      };
    }
  }
  return null;
}

function factoriesForDebugType(type) {
  return debugTrackerFactories
    .filter((entry) => entry.type === '*' || entry.type === String(type))
    .map((entry) => entry.factory);
}

function deliverDebugTrackerMessage(trackers, direction, message) {
  for (const tracker of trackers) {
    if (!tracker || typeof tracker !== 'object') continue;
    try {
      if (direction === 'toAdapter') {
        if (typeof tracker.onWillReceiveMessage === 'function') tracker.onWillReceiveMessage(message);
      } else if (typeof tracker.onDidSendMessage === 'function') {
        tracker.onDidSendMessage(message);
      }
    } catch (err) {
      bridge.log(`debug tracker callback failed: ${err && err.message ? err.message : err}`);
    }
  }
}

function dispatchDebugTrackerMessage(sessionId, direction, message) {
  const id = String(sessionId === undefined || sessionId === null ? '' : sessionId);
  if (!id) return;
  const trackers = debugTrackersBySession.get(id);
  if (!trackers) {
    if (!id.startsWith('bucode-debug-')) return;
    let list = pendingDebugTrackerMessages.get(id);
    if (!list) {
      list = [];
      pendingDebugTrackerMessages.set(id, list);
    }
    if (list.length < 500) list.push({ direction, message });
    return;
  }
  deliverDebugTrackerMessage(trackers, direction, message);
}

function createDebugSessionTrackers(session) {
  const trackers = [];
  for (const factory of factoriesForDebugType(session.type)) {
    if (!factory || typeof factory.createDebugAdapterTracker !== 'function') continue;
    try {
      const tracker = factory.createDebugAdapterTracker(session);
      if (!tracker || typeof tracker !== 'object') continue;
      trackers.push(tracker);
      if (typeof tracker.onWillStartSession === 'function') tracker.onWillStartSession();
    } catch (err) {
      bridge.log(`createDebugAdapterTracker failed: ${err && err.message ? err.message : err}`);
    }
  }
  debugTrackersBySession.set(session.id, trackers);
  const pending = pendingDebugTrackerMessages.get(session.id);
  if (pending) {
    pendingDebugTrackerMessages.delete(session.id);
    for (const item of pending) {
      deliverDebugTrackerMessage(trackers, item.direction, item.message);
    }
  }
}

function terminateDebugSessionTrackers(sessionId) {
  const id = String(sessionId === undefined || sessionId === null ? '' : sessionId);
  pendingDebugTrackerMessages.delete(id);
  const trackers = debugTrackersBySession.get(id);
  if (!trackers) return;
  debugTrackersBySession.delete(id);
  for (const tracker of trackers) {
    if (!tracker || typeof tracker !== 'object') continue;
    try {
      if (typeof tracker.onWillStopSession === 'function') tracker.onWillStopSession();
    } catch (err) {
      bridge.log(`debug tracker stop failed: ${err && err.message ? err.message : err}`);
    }
    try {
      if (typeof tracker.dispose === 'function') tracker.dispose();
    } catch (_err) {
      // ignore
    }
  }
}

function dispatchDebugTrackerExit(sessionId, code) {
  const id = String(sessionId === undefined || sessionId === null ? '' : sessionId);
  const trackers = debugTrackersBySession.get(id);
  if (!trackers) return;
  for (const tracker of trackers) {
    if (!tracker || typeof tracker.onExit !== 'function') continue;
    try {
      tracker.onExit(typeof code === 'number' ? code : undefined, undefined);
    } catch (err) {
      bridge.log(`debug tracker exit failed: ${err && err.message ? err.message : err}`);
    }
  }
}

function dispatchDebugCustomEvent(sessionId, event, body) {
  if (!onDidReceiveDebugSessionCustomEventEmitter) return;
  const session =
    activeDebugSession && String(activeDebugSession.id) === String(sessionId)
      ? activeDebugSession
      : undefined;
  if (!session && (!sessionId || !String(sessionId).startsWith('bucode-debug-'))) return;
  const debugSession = session || new DebugSession(String(sessionId || ''), '', '', {});
  onDidReceiveDebugSessionCustomEventEmitter.fire({
    session: debugSession,
    event: String(event === undefined || event === null ? '' : event),
    body,
  });
}

function applyDebugState(sessionWire, breakpointsWire) {
  let nextSession;
  if (sessionWire && typeof sessionWire === 'object') {
    const id = String(sessionWire.id === undefined || sessionWire.id === null ? '' : sessionWire.id);
    const type =
      sessionWire.type !== undefined && sessionWire.type !== null
        ? sessionWire.type
        : sessionWire.debugType;
    let workspaceFolder;
    const root = sessionWire.workspaceFolder;
    const folders = workspace.workspaceFolders;
    if (root && Array.isArray(folders) && folders.length > 0) {
      const rootNorm = normalizeDebugPath(root);
      workspaceFolder =
        folders.find((folder) => normalizeDebugPath(folder.uri.fsPath) === rootNorm) || folders[0];
    }
    if (!workspaceFolder && root) {
      workspaceFolder = {
        uri: Uri.file(String(root)),
        name: nodePath.basename(String(root)),
        index: 0,
      };
    }
    nextSession = new DebugSession(
      id,
      type,
      sessionWire.name,
      sessionWire.configuration,
      workspaceFolder
    );
  }
  const previous = activeDebugSession;
  if (previous && (!nextSession || nextSession.id !== previous.id)) {
    terminateDebugSessionTrackers(previous.id);
    activeDebugSession = undefined;
    activeDebugConsole = undefined;
    applyActiveStackItem(undefined);
    onDidChangeActiveDebugSessionEmitter.fire(undefined);
    onDidTerminateDebugSessionEmitter.fire(previous);
  }
  if (nextSession) {
    if (!previous || nextSession.id !== previous.id) {
      activeDebugSession = nextSession;
      activeDebugConsole = new DebugConsole(nextSession.id);
      createDebugSessionTrackers(nextSession);
      applyActiveStackItem(undefined);
      onDidChangeActiveDebugSessionEmitter.fire(nextSession);
      onDidStartDebugSessionEmitter.fire(nextSession);
    } else {
      previous.type = nextSession.type;
      previous.name = nextSession.name;
      previous.configuration = nextSession.configuration;
      previous.workspaceFolder = nextSession.workspaceFolder;
    }
  }
  applyDebugBreakpoints(breakpointsWire);
}

async function debugStartDebugging(folder, nameOrConfiguration) {
  let target;
  if (typeof nameOrConfiguration === 'string') {
    target = nameOrConfiguration;
  } else if (nameOrConfiguration && typeof nameOrConfiguration === 'object') {
    try {
      target = JSON.parse(JSON.stringify(nameOrConfiguration));
    } catch (err) {
      return Promise.reject(
        new Error(
          `startDebugging: configuration is not serializable: ${err && err.message ? err.message : err}`
        )
      );
    }
  } else {
    return Promise.reject(new Error('startDebugging requires a configuration name or object'));
  }
  if (typeof bridge.startDebugging !== 'function') {
    return Promise.reject(new Error('extension host bridge is not installed'));
  }
  let folderPath;
  if (folder && typeof folder === 'object' && folder.uri) {
    folderPath = folder.uri.fsPath;
  } else if (typeof folder === 'string' && folder) {
    folderPath = folder;
  }
  if (typeof target === 'string') {
    const found = findWorkspaceDebugConfiguration(folderPath, target);
    if (found) target = found;
  }
  if (target && typeof target === 'object' && !Array.isArray(target)) {
    const isCompound = Array.isArray(target.configurations);
    if (!isCompound) {
      target = await resolveDebugConfigurationWithProviders(folderPath, target);
      if (!target) return false;
    }
  }
  return bridge.startDebugging(bridge.nextId(), target, folderPath);
}

function debugStopDebugging(session) {
  if (typeof bridge.stopDebugging !== 'function') {
    return Promise.reject(new Error('extension host bridge is not installed'));
  }
  const sessionId =
    session && typeof session === 'object' && typeof session.id === 'string'
      ? session.id
      : undefined;
  return bridge.stopDebugging(bridge.nextId(), sessionId);
}

function debugAddBreakpoints(breakpoints) {
  const list = Array.isArray(breakpoints) ? breakpoints : [];
  const added = [];
  const wire = [];
  for (const bp of list) {
    if (!bp || typeof bp !== 'object') continue;
    if (isFunctionBreakpoint(bp)) {
      const name = String(bp.functionName || '');
      if (!name) continue;
      if (typeof bp.id !== 'string' || !bp.id) {
        bp.id = functionBreakpointId(name);
      }
      if (!debugBreakpoints.has(bp.id)) {
        debugBreakpoints.set(bp.id, bp);
        added.push(bp);
      }
      wire.push(breakpointToWire(bp));
      continue;
    }
    const source = sourceBreakpointPathAndLine(bp);
    if (!source.path) continue;
    if (typeof bp.id !== 'string' || !bp.id) {
      bp.id = debugBreakpointId(source.path, source.line, source.column);
    }
    if (!debugBreakpoints.has(bp.id)) {
      debugBreakpoints.set(bp.id, bp);
      added.push(bp);
    }
    wire.push(breakpointToWire(bp));
  }
  enqueueBreakpointsEvent(added, [], []);
  if (wire.length === 0) return;
  if (typeof bridge.addBreakpoints !== 'function') return;
  bridge.addBreakpoints(bridge.nextId(), wire).catch((err) => {
    const removed = [];
    for (const bp of added) {
      if (debugBreakpoints.get(bp.id) === bp) {
        debugBreakpoints.delete(bp.id);
        removed.push(bp);
      }
    }
    enqueueBreakpointsEvent([], removed, []);
    bridge.log(`addBreakpoints failed: ${err && err.message ? err.message : err}`);
  });
}

function debugRemoveBreakpoints(breakpoints) {
  const list = Array.isArray(breakpoints) ? breakpoints : [];
  const removed = [];
  const wire = [];
  for (const bp of list) {
    if (!bp || typeof bp !== 'object') continue;
    if (isFunctionBreakpoint(bp)) {
      const name = String(bp.functionName || '');
      let id = typeof bp.id === 'string' && bp.id ? bp.id : functionBreakpointId(name);
      let existing = debugBreakpoints.get(id);
      if (!existing && name) {
        for (const candidate of debugBreakpoints.values()) {
          if (isFunctionBreakpoint(candidate) && String(candidate.functionName || '') === name) {
            existing = candidate;
            id = candidate.id;
            break;
          }
        }
      }
      if (existing && isFunctionBreakpoint(existing)) {
        debugBreakpoints.delete(id);
        removed.push(existing);
      }
      if (name) wire.push(breakpointToWire(existing || bp));
      continue;
    }
    const source = sourceBreakpointPathAndLine(bp);
    let id =
      typeof bp.id === 'string' && bp.id
        ? bp.id
        : debugBreakpointId(source.path, source.line, source.column);
    let existing = debugBreakpoints.get(id);
    if (!existing && source.path) {
      for (const candidate of debugBreakpoints.values()) {
        if (isFunctionBreakpoint(candidate)) continue;
        const loc = sourceBreakpointPathAndLine(candidate);
        if (
          loc.line === source.line &&
          loc.column === source.column &&
          normalizeDebugPath(loc.path) === normalizeDebugPath(source.path)
        ) {
          existing = candidate;
          id = candidate.id;
          break;
        }
      }
    }
    if (existing && !isFunctionBreakpoint(existing)) {
      debugBreakpoints.delete(id);
      removed.push(existing);
    }
    if (source.path) wire.push(breakpointToWire(existing || bp));
  }
  enqueueBreakpointsEvent([], removed, []);
  if (wire.length === 0) return;
  if (typeof bridge.removeBreakpoints !== 'function') return;
  bridge.removeBreakpoints(bridge.nextId(), wire).catch((err) => {
    bridge.log(`removeBreakpoints failed: ${err && err.message ? err.message : err}`);
  });
}

const debug = {
  get activeDebugSession() {
    return activeDebugSession;
  },
  get activeDebugConsole() {
    return activeDebugConsole || idleDebugConsole;
  },
  get activeStackItem() {
    return activeStackItem;
  },
  get breakpoints() {
    return Array.from(debugBreakpoints.values());
  },
  onDidChangeActiveDebugSession: onDidChangeActiveDebugSessionEmitter.event,
  onDidChangeActiveStackItem: onDidChangeActiveStackItemEmitter.event,
  onDidStartDebugSession: onDidStartDebugSessionEmitter.event,
  onDidTerminateDebugSession: onDidTerminateDebugSessionEmitter.event,
  onDidReceiveDebugSessionCustomEvent: onDidReceiveDebugSessionCustomEventEmitter.event,
  onDidChangeBreakpoints: onDidChangeBreakpointsEmitter.event,
  startDebugging(folder, nameOrConfiguration) {
    return debugStartDebugging(folder, nameOrConfiguration);
  },
  stopDebugging(session) {
    return debugStopDebugging(session);
  },
  registerDebugConfigurationProvider(debugType, provider, triggerKind) {
    if (!provider || typeof provider !== 'object') {
      throw new Error('debug configuration provider must be an object');
    }
    const type = String(debugType);
    const token = ++debugConfigProviderCounter;
    const kind = typeof triggerKind === 'number' ? triggerKind : 1;
    debugConfigProviders.push({ type, provider, triggerKind: kind, token });
    return new Disposable(() => {
      const index = debugConfigProviders.findIndex((entry) => entry.token === token);
      if (index >= 0) debugConfigProviders.splice(index, 1);
    });
  },
  registerDebugAdapterDescriptorFactory(debugType, factory) {
    if (!factory || typeof factory !== 'object') {
      throw new Error('debug adapter descriptor factory must be an object');
    }
    const type = String(debugType);
    const token = ++debugAdapterDescriptorFactoryCounter;
    debugAdapterDescriptorFactories.push({ type, factory, token });
    return new Disposable(() => {
      const index = debugAdapterDescriptorFactories.findIndex((entry) => entry.token === token);
      if (index >= 0) debugAdapterDescriptorFactories.splice(index, 1);
    });
  },
  registerDebugAdapterTrackerFactory(debugType, factory) {
    if (!factory || typeof factory !== 'object') {
      throw new Error('debug adapter tracker factory must be an object');
    }
    const type = String(debugType);
    const token = ++debugTrackerFactoryCounter;
    debugTrackerFactories.push({ type, factory, token });
    return new Disposable(() => {
      const index = debugTrackerFactories.findIndex((entry) => entry.token === token);
      if (index >= 0) debugTrackerFactories.splice(index, 1);
    });
  },
  registerDebugVisualizationProvider(_id, _provider) {
    return new Disposable(() => {});
  },
  registerDebugVisualizationTreeProvider(_id, _provider) {
    return new Disposable(() => {});
  },
  addBreakpoints(breakpoints) {
    debugAddBreakpoints(breakpoints);
  },
  removeBreakpoints(breakpoints) {
    debugRemoveBreakpoints(breakpoints);
  },
};

  return {
    debug,
    DebugSession,
    DebugConsole,
    DebugThread,
    DebugStackFrame,
    DebugConfigurationProviderTriggerKind,
    Breakpoint,
    SourceBreakpoint,
    FunctionBreakpoint,
    dispatch: {
      debugState(activeSession, breakpoints) {
        applyDebugState(activeSession, breakpoints);
      },
      debugBreakpoints(breakpoints) {
        applyDebugBreakpoints(breakpoints);
      },
      debugTrackerMessage(sessionId, direction, message) {
        dispatchDebugTrackerMessage(sessionId, direction, message);
      },
      debugTrackerExit(sessionId, code) {
        dispatchDebugTrackerExit(sessionId, code);
      },
      debugCustomEvent(sessionId, event, body) {
        dispatchDebugCustomEvent(sessionId, event, body);
      },
      debugConsoleAppend(sessionId, text, newline) {
        if (typeof bridge.debugConsoleAppend !== 'function') return;
        const targetId =
          sessionId === undefined || sessionId === null
            ? activeDebugSession && activeDebugSession.id
            : String(sessionId);
        bridge.debugConsoleAppend(targetId, String(text === undefined || text === null ? '' : text), Boolean(newline));
      },
      debugProvideConfigurations(msg) {
        return provideDebugConfigurationsFromProviders(msg);
      },
      debugResolveConfiguration(msg) {
        return dispatchDebugResolveConfiguration(msg);
      },
      debugAdapterDescriptor(msg) {
        return resolveDebugAdapterDescriptorRequest(msg);
      },
    },
  };
};
