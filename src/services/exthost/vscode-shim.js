// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// Minimal `vscode` API shim for bucode's Bun extension host.
//
// The host script installs a bridge object on `globalThis.__bucodeBridge`
// before this module is loaded (extensions resolve `require('vscode')` to this
// file through NODE_PATH). Everything here is plain JavaScript with no npm
// dependencies; only the subset of the VS Code API documented in
// `src/services/exthost.rs` is implemented. Unknown/unsupported members are
// simply absent or guarded no-ops so an extension can still load.

'use strict';

const nodePath = require('node:path');

function standaloneBridge() {
  return {
    send() {},
    log(message) {
      if (typeof console !== 'undefined' && console.error) console.error(message);
    },
    nextId() {
      return 0;
    },
    getSettings() {
      return {};
    },
    getWorkspaceRoot() {
      return null;
    },
    getActiveSnapshot() {
      return null;
    },
    getDocument() {
      return undefined;
    },
    registerCommand() {},
    unregisterCommand() {},
    executeCommand() {
      return Promise.reject(new Error('extension host bridge is not installed'));
    },
    requestEdit() {
      return Promise.resolve(false);
    },
    getCommands() {
      return [];
    },
  };
}

const bridge = globalThis.__bucodeBridge || standaloneBridge();

// ---------------------------------------------------------------------------
// Basic value types
// ---------------------------------------------------------------------------

class Disposable {
  constructor(callOnDispose) {
    this._callOnDispose = callOnDispose;
    this._disposed = false;
  }
  dispose() {
    if (this._disposed) return;
    this._disposed = true;
    try {
      if (typeof this._callOnDispose === 'function') {
        this._callOnDispose();
      } else if (this._callOnDispose && typeof this._callOnDispose.dispose === 'function') {
        this._callOnDispose.dispose();
      }
    } catch (err) {
      bridge.log(`dispose failed: ${err && err.stack ? err.stack : err}`);
    }
  }
  static from(...disposables) {
    return new Disposable(() => {
      for (const d of disposables) {
        if (d && typeof d.dispose === 'function') d.dispose();
      }
    });
  }
}

class EventEmitter {
  constructor() {
    this._listeners = [];
    this._disposed = false;
    this.event = (listener, thisArgs, disposables) => {
      if (typeof listener !== 'function') {
        throw new Error('EventEmitter.event requires a listener function');
      }
      const entry = { listener, thisArgs };
      this._listeners.push(entry);
      const disposable = new Disposable(() => {
        const idx = this._listeners.indexOf(entry);
        if (idx >= 0) this._listeners.splice(idx, 1);
      });
      if (Array.isArray(disposables)) disposables.push(disposable);
      return disposable;
    };
  }
  fire(data) {
    if (this._disposed) return;
    for (const entry of this._listeners.slice()) {
      try {
        entry.listener.call(entry.thisArgs, data);
      } catch (err) {
        bridge.log(`event listener failed: ${err && err.stack ? err.stack : err}`);
      }
    }
  }
  dispose() {
    this._disposed = true;
    this._listeners.length = 0;
  }
}

class Position {
  constructor(line, character) {
    if (typeof line !== 'number' || typeof character !== 'number' || Number.isNaN(line) || Number.isNaN(character)) {
      throw new Error('Illegal argument: Position requires numeric line and character');
    }
    if (line < 0 || character < 0) {
      throw new Error(`Illegal argument: Position (${line}, ${character}) is negative`);
    }
    this.line = Math.trunc(line);
    this.character = Math.trunc(character);
  }
  compareTo(other) {
    if (this.line < other.line) return -1;
    if (this.line > other.line) return 1;
    if (this.character < other.character) return -1;
    if (this.character > other.character) return 1;
    return 0;
  }
  isBefore(other) {
    return this.compareTo(other) < 0;
  }
  isBeforeOrEqual(other) {
    return this.compareTo(other) <= 0;
  }
  isAfter(other) {
    return this.compareTo(other) > 0;
  }
  isAfterOrEqual(other) {
    return this.compareTo(other) >= 0;
  }
  isEqual(other) {
    return this.line === other.line && this.character === other.character;
  }
  translate(lineDeltaOrChange, characterDelta) {
    if (lineDeltaOrChange && typeof lineDeltaOrChange === 'object') {
      const line = this.line + (lineDeltaOrChange.lineDelta || 0);
      const character = this.character + (lineDeltaOrChange.characterDelta || 0);
      return new Position(Math.max(0, line), Math.max(0, character));
    }
    return new Position(
      Math.max(0, this.line + (lineDeltaOrChange || 0)),
      Math.max(0, this.character + (characterDelta || 0))
    );
  }
  with(lineOrChange, character) {
    if (lineOrChange && typeof lineOrChange === 'object') {
      return new Position(
        lineOrChange.line !== undefined ? lineOrChange.line : this.line,
        lineOrChange.character !== undefined ? lineOrChange.character : this.character
      );
    }
    return new Position(
      lineOrChange !== undefined && lineOrChange !== null ? lineOrChange : this.line,
      character !== undefined && character !== null ? character : this.character
    );
  }
}

class Range {
  constructor(startOrLine, endOrChar, endLine, endChar) {
    let start;
    let end;
    if (typeof startOrLine === 'number') {
      start = new Position(startOrLine, endOrChar);
      end = new Position(endLine, endChar);
    } else {
      start = asPosition(startOrLine);
      end = asPosition(endOrChar);
    }
    if (start.compareTo(end) > 0) {
      const tmp = start;
      start = end;
      end = tmp;
    }
    this.start = start;
    this.end = end;
  }
  get isEmpty() {
    return this.start.isEqual(this.end);
  }
  get isSingleLine() {
    return this.start.line === this.end.line;
  }
  contains(positionOrRange) {
    if (positionOrRange instanceof Range || (positionOrRange && positionOrRange.start && positionOrRange.end)) {
      return this.contains(positionOrRange.start) && this.contains(positionOrRange.end);
    }
    const p = asPosition(positionOrRange);
    return this.start.isBeforeOrEqual(p) && this.end.isAfterOrEqual(p);
  }
  intersection(other) {
    const start = this.start.isAfter(other.start) ? this.start : other.start;
    const end = this.end.isBefore(other.end) ? this.end : other.end;
    if (start.isAfter(end)) return undefined;
    return new Range(start, end);
  }
  union(other) {
    const start = this.start.isBefore(other.start) ? this.start : other.start;
    const end = this.end.isAfter(other.end) ? this.end : other.end;
    return new Range(start, end);
  }
  isEqual(other) {
    return this.start.isEqual(other.start) && this.end.isEqual(other.end);
  }
  with(startOrChange, end) {
    if (startOrChange && typeof startOrChange === 'object' && !(startOrChange instanceof Position)) {
      return new Range(
        startOrChange.start !== undefined ? asPosition(startOrChange.start) : this.start,
        startOrChange.end !== undefined ? asPosition(startOrChange.end) : this.end
      );
    }
    return new Range(
      startOrChange !== undefined && startOrChange !== null ? asPosition(startOrChange) : this.start,
      end !== undefined && end !== null ? asPosition(end) : this.end
    );
  }
}

class Selection extends Range {
  constructor(anchorOrLine, activeOrChar, activeLine, activeChar) {
    let anchor;
    let active;
    if (typeof anchorOrLine === 'number') {
      anchor = new Position(anchorOrLine, activeOrChar);
      active = new Position(activeLine, activeChar);
    } else {
      anchor = asPosition(anchorOrLine);
      active = asPosition(activeOrChar);
    }
    super(anchor, active);
    this.anchor = anchor;
    this.active = active;
  }
  get isReversed() {
    return this.anchor.isAfter(this.active);
  }
}

class Location {
  constructor(uri, rangeOrPosition) {
    this.uri = uri;
    this.range = rangeOrPosition instanceof Range ? rangeOrPosition : new Range(rangeOrPosition, rangeOrPosition);
  }
}

class Uri {
  constructor(scheme, authority, path, query, fragment) {
    this.scheme = scheme || 'file';
    this.authority = authority || '';
    this.path = path || '';
    this.query = query || '';
    this.fragment = fragment || '';
  }
  get fsPath() {
    return this.path;
  }
  toString() {
    if (this.scheme === 'file') {
      const encoded = encodeURI(this.path).replace(/#/g, '%23').replace(/\?/g, '%3F');
      return `file://${encoded}`;
    }
    const authority = this.authority ? `//${this.authority}` : '';
    let result = `${this.scheme}:${authority}${this.path}`;
    if (this.query) result += `?${this.query}`;
    if (this.fragment) result += `#${this.fragment}`;
    return result;
  }
  toJSON() {
    return {
      scheme: this.scheme,
      authority: this.authority,
      path: this.path,
      query: this.query,
      fragment: this.fragment,
    };
  }
  with(change) {
    return new Uri(
      change.scheme !== undefined ? change.scheme : this.scheme,
      change.authority !== undefined ? change.authority : this.authority,
      change.path !== undefined ? change.path : this.path,
      change.query !== undefined ? change.query : this.query,
      change.fragment !== undefined ? change.fragment : this.fragment
    );
  }
  static file(path) {
    return new Uri('file', '', String(path), '', '');
  }
  static from(components) {
    return new Uri(
      components.scheme,
      components.authority,
      components.path,
      components.query,
      components.fragment
    );
  }
  static parse(value) {
    const text = String(value);
    const match = /^([a-zA-Z][a-zA-Z0-9+.-]*):(?:\/\/([^/?#]*))?([^?#]*)(?:\?([^#]*))?(?:#(.*))?$/.exec(text);
    if (!match) {
      return new Uri('file', '', text, '', '');
    }
    let path = match[3] || '';
    try {
      path = decodeURIComponent(path);
    } catch (_err) {
      // Keep the raw path when it contains malformed escapes.
    }
    return new Uri(match[1], match[2] || '', path, match[4] || '', match[5] || '');
  }
  static joinPath(base, ...segments) {
    const joined = nodePath.posix.join(base.path, ...segments);
    return base.with({ path: joined });
  }
}

class MarkdownString {
  constructor(value, supportThemeIcons) {
    this.value = value || '';
    this.isTrusted = false;
    this.supportThemeIcons = !!supportThemeIcons;
    this.supportHtml = false;
  }
  appendText(value) {
    this.value += String(value);
    return this;
  }
  appendMarkdown(value) {
    this.value += String(value);
    return this;
  }
  appendCodeblock(code, language) {
    this.value += `\n\`\`\`${language || ''}\n${code || ''}\n\`\`\`\n`;
    return this;
  }
}

class TextEdit {
  constructor(range, newText) {
    this.range = asRange(range);
    this.newText = String(newText);
  }
  static replace(range, newText) {
    return new TextEdit(range, newText);
  }
  static insert(position, newText) {
    const p = asPosition(position);
    return new TextEdit(new Range(p, p), newText);
  }
  static delete(range) {
    return new TextEdit(range, '');
  }
  static setEndOfLine() {
    return new TextEdit(new Range(0, 0, 0, 0), '');
  }
}

class WorkspaceEdit {
  constructor() {
    this._edits = [];
  }
  replace(uri, range, newText) {
    this._edits.push({ uri, start: asRange(range).start, end: asRange(range).end, text: String(newText) });
  }
  insert(uri, position, newText) {
    const p = asPosition(position);
    this._edits.push({ uri, start: p, end: p, text: String(newText) });
  }
  delete(uri, range) {
    const r = asRange(range);
    this._edits.push({ uri, start: r.start, end: r.end, text: '' });
  }
  entries() {
    return this._edits.slice();
  }
  get size() {
    return this._edits.length;
  }
}

class CancellationError extends Error {
  constructor() {
    super('Canceled');
    this.name = 'Canceled';
  }
}

class CancellationTokenSource {
  constructor() {
    this._emitter = new EventEmitter();
    const token = {
      isCancellationRequested: false,
      onCancellationRequested: this._emitter.event,
    };
    this.token = token;
  }
  cancel() {
    if (!this.token.isCancellationRequested) {
      this.token.isCancellationRequested = true;
      this._emitter.fire();
    }
  }
  dispose() {
    this._emitter.dispose();
  }
}

function asPosition(value) {
  if (value instanceof Position) return value;
  if (value && typeof value.line === 'number' && typeof value.character === 'number') {
    return new Position(value.line, value.character);
  }
  throw new Error('Expected a Position-like value with line and character');
}

function asRange(value) {
  if (value instanceof Range) return value;
  if (value && value.start && value.end) {
    return new Range(asPosition(value.start), asPosition(value.end));
  }
  throw new Error('Expected a Range-like value with start and end');
}

function serializePosition(pos) {
  const p = asPosition(pos);
  return { line: p.line, character: p.character };
}

// ---------------------------------------------------------------------------
// Text documents / editors
// ---------------------------------------------------------------------------

function computeLines(text) {
  const source = String(text);
  const lines = [];
  let start = 0;
  for (let i = 0; i < source.length; i++) {
    const code = source.charCodeAt(i);
    if (code === 10) {
      lines.push({ text: source.slice(start, i), start, end: i, breakEnd: i + 1 });
      start = i + 1;
    } else if (code === 13) {
      if (i + 1 < source.length && source.charCodeAt(i + 1) === 10) {
        lines.push({ text: source.slice(start, i), start, end: i, breakEnd: i + 2 });
        i++;
        start = i + 1;
      } else {
        lines.push({ text: source.slice(start, i), start, end: i, breakEnd: i + 1 });
        start = i + 1;
      }
    }
  }
  lines.push({ text: source.slice(start), start, end: source.length, breakEnd: source.length });
  return lines;
}

class TextLine {
  constructor(lineNumber, info, isLast) {
    this.lineNumber = lineNumber;
    this.text = info.text;
    this.range = new Range(lineNumber, 0, lineNumber, info.text.length);
    this.rangeIncludingLineBreak = isLast
      ? this.range
      : new Range(lineNumber, 0, lineNumber + 1, 0);
    const match = /^\s*/.exec(info.text);
    this.firstNonWhitespaceCharacterIndex = match ? match[0].length : 0;
    this.isEmptyOrWhitespace = info.text.trim().length === 0;
  }
}

class TextDocument {
  constructor(snapshot) {
    this._text = snapshot.text === undefined || snapshot.text === null ? '' : String(snapshot.text);
    this.uri = Uri.file(snapshot.path);
    this.fileName = String(snapshot.path);
    this.languageId = snapshot.languageId || 'plaintext';
    this.version = typeof snapshot.version === 'number' ? snapshot.version : 1;
    this.isDirty = false;
    this.isUntitled = false;
    this.isClosed = false;
    this.eol = 2; // EndOfLine.LF
    this.encoding = 'utf8';
    this._lines = computeLines(this._text);
  }
  get lineCount() {
    return this._lines.length;
  }
  lineAt(lineOrPosition) {
    const line = typeof lineOrPosition === 'number' ? lineOrPosition : lineOrPosition.line;
    if (!Number.isInteger(line) || line < 0 || line >= this._lines.length) {
      throw new Error(`Illegal value for line: ${line}`);
    }
    return new TextLine(line, this._lines[line], line === this._lines.length - 1);
  }
  getText(range) {
    if (!range) return this._text;
    const r = asRange(range);
    const start = this.offsetAt(r.start);
    const end = this.offsetAt(r.end);
    return this._text.slice(Math.min(start, end), Math.max(start, end));
  }
  offsetAt(position) {
    const p = asPosition(position);
    if (p.line >= this._lines.length) return this._text.length;
    const info = this._lines[p.line];
    const character = Math.max(0, Math.min(p.character, info.text.length));
    return info.start + character;
  }
  positionAt(offset) {
    const clamped = Math.max(0, Math.min(Math.trunc(offset), this._text.length));
    let lo = 0;
    let hi = this._lines.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (this._lines[mid].start <= clamped) lo = mid;
      else hi = mid - 1;
    }
    const info = this._lines[lo];
    return new Position(lo, Math.min(clamped - info.start, info.text.length));
  }
  validatePosition(position) {
    const p = asPosition(position);
    if (p.line >= this._lines.length) {
      const last = this._lines.length - 1;
      return new Position(last, this._lines[last].text.length);
    }
    const info = this._lines[p.line];
    return new Position(p.line, Math.min(p.character, info.text.length));
  }
  validateRange(range) {
    const r = asRange(range);
    return new Range(this.validatePosition(r.start), this.validatePosition(r.end));
  }
  save() {
    return Promise.resolve(false);
  }
}

class TextEditorEdit {
  constructor(edits) {
    this._edits = edits;
  }
  insert(position, text) {
    const p = serializePosition(position);
    this._edits.push({ start: p, end: p, text: String(text) });
  }
  replace(rangeOrPosition, text) {
    if (rangeOrPosition instanceof Position || (rangeOrPosition && rangeOrPosition.start === undefined && typeof rangeOrPosition.line === 'number')) {
      const p = serializePosition(rangeOrPosition);
      this._edits.push({ start: p, end: p, text: String(text) });
      return;
    }
    const r = asRange(rangeOrPosition);
    this._edits.push({ start: serializePosition(r.start), end: serializePosition(r.end), text: String(text) });
  }
  delete(range) {
    const r = asRange(range);
    this._edits.push({ start: serializePosition(r.start), end: serializePosition(r.end), text: '' });
  }
  setEndOfLine() {}
}

function documentCacheKey(snapshot) {
  return `${snapshot.path}\u0000${snapshot.languageId || ''}\u0000${snapshot.version || 0}\u0000${
    snapshot.text === undefined || snapshot.text === null ? '' : snapshot.text
  }`;
}

const documentCache = new Map();

function documentFromSnapshot(snapshot) {
  if (!snapshot || !snapshot.path) return undefined;
  const key = documentCacheKey(snapshot);
  for (const [cachedKey, doc] of documentCache) {
    if (cachedKey === key) return doc;
  }
  // Drop stale entries for the same path/version with older text.
  for (const cachedKey of documentCache.keys()) {
    if (cachedKey.startsWith(`${snapshot.path}\u0000`)) documentCache.delete(cachedKey);
  }
  const doc = new TextDocument(snapshot);
  documentCache.set(key, doc);
  return doc;
}

class TextEditor {
  constructor(document) {
    this.document = document;
    this.selection = new Selection(0, 0, 0, 0);
    this.selections = [this.selection];
    this.options = { tabSize: 4, insertSpaces: true };
    this.viewColumn = 1;
    this.visible = true;
  }
  edit(callback) {
    if (typeof callback !== 'function') {
      return Promise.reject(new Error('edit requires a callback'));
    }
    const snapshot = bridge.getActiveSnapshot ? bridge.getActiveSnapshot() : null;
    const path = this.document ? this.document.fileName : snapshot && snapshot.path;
    if (!path) return Promise.resolve(false);
    const edits = [];
    try {
      callback(new TextEditorEdit(edits));
    } catch (err) {
      bridge.log(`edit callback failed: ${err && err.stack ? err.stack : err}`);
      return Promise.resolve(false);
    }
    if (edits.length === 0) return Promise.resolve(true);
    const requestId = bridge.nextId();
    return Promise.resolve(bridge.requestEdit(requestId, path, edits)).then((ok) => ok !== false);
  }
  revealRange() {}
  setDecorations() {}
  show() {}
  hide() {}
  insertSnippet() {
    return Promise.resolve(true);
  }
}

let cachedActiveKey = null;
let cachedEditor = null;

function activeEditor() {
  const snapshot = bridge.getActiveSnapshot ? bridge.getActiveSnapshot() : null;
  if (!snapshot || !snapshot.path) {
    cachedActiveKey = null;
    cachedEditor = null;
    return undefined;
  }
  const key = documentCacheKey(snapshot);
  if (cachedActiveKey === key && cachedEditor) return cachedEditor;
  const doc = documentFromSnapshot(snapshot);
  if (!doc) return undefined;
  cachedActiveKey = key;
  cachedEditor = new TextEditor(doc);
  return cachedEditor;
}

// ---------------------------------------------------------------------------
// Event emitters (document / configuration / active editor)
// ---------------------------------------------------------------------------

const onDidChangeActiveTextEditorEmitter = new EventEmitter();
const onDidChangeConfigurationEmitter = new EventEmitter();
const onDidOpenTextDocumentEmitter = new EventEmitter();
const onDidChangeTextDocumentEmitter = new EventEmitter();
const onDidSaveTextDocumentEmitter = new EventEmitter();
const onDidCloseTextDocumentEmitter = new EventEmitter();
const onDidChangeTextEditorSelectionEmitter = new EventEmitter();
const onDidChangeVisibleTextEditorsEmitter = new EventEmitter();
const onDidChangeExtensionsEmitter = new EventEmitter();

bridge.dispatch = {
  activeEditorChanged(snapshot) {
    cachedActiveKey = null;
    cachedEditor = null;
    const editor = snapshot ? activeEditor() : undefined;
    onDidChangeActiveTextEditorEmitter.fire(editor);
    onDidChangeVisibleTextEditorsEmitter.fire(editor ? [editor] : []);
  },
  configurationChanged(section) {
    cachedActiveKey = null;
    onDidChangeConfigurationEmitter.fire({
      affectsConfiguration(requested) {
        if (!section || !requested) return true;
        return requested === section || String(requested).startsWith(`${section}.`) || String(section).startsWith(`${requested}.`);
      },
    });
  },
  documentOpened(snapshot) {
    const doc = documentFromSnapshot(snapshot);
    if (doc) onDidOpenTextDocumentEmitter.fire(doc);
  },
  documentChanged(snapshot) {
    const doc = documentFromSnapshot(snapshot);
    if (!doc) return;
    onDidChangeTextDocumentEmitter.fire({
      document: doc,
      contentChanges: [],
      reason: undefined,
    });
  },
  documentSaved(snapshot) {
    const doc = documentFromSnapshot(snapshot);
    if (doc) onDidSaveTextDocumentEmitter.fire(doc);
  },
};

// ---------------------------------------------------------------------------
// Status bar / output
// ---------------------------------------------------------------------------

const StatusBarAlignment = { Left: 1, Right: 2 };
let statusBarCounter = 0;

function tooltipToString(tooltip) {
  if (tooltip === undefined || tooltip === null) return null;
  if (typeof tooltip === 'string') return tooltip;
  if (typeof tooltip.value === 'string') return tooltip.value;
  return String(tooltip);
}

function commandToString(command) {
  if (command === undefined || command === null) return null;
  if (typeof command === 'string') return command;
  if (typeof command.command === 'string') return command.command;
  return String(command);
}

function createStatusBarItem(alignmentOrId, priority) {
  const id = `statusbar.${++statusBarCounter}`;
  let text = '';
  let tooltip;
  let command;
  let color;
  let backgroundColor;
  let itemName = '';
  let visible = false;
  let disposed = false;

  const emit = () => {
    if (disposed) return;
    bridge.send({
      type: 'statusBar',
      id,
      text: String(text === undefined || text === null ? '' : text),
      tooltip: tooltipToString(tooltip),
      command: commandToString(command),
      visible,
    });
  };

  const item = {
    alignment: typeof alignmentOrId === 'number' ? alignmentOrId : StatusBarAlignment.Left,
    priority: typeof priority === 'number' ? priority : typeof alignmentOrId === 'number' ? priority || 0 : 0,
    get id() {
      return id;
    },
    get text() {
      return text;
    },
    set text(value) {
      text = value;
      emit();
    },
    get tooltip() {
      return tooltip;
    },
    set tooltip(value) {
      tooltip = value;
      emit();
    },
    get command() {
      return command;
    },
    set command(value) {
      command = value;
      emit();
    },
    get color() {
      return color;
    },
    set color(value) {
      color = value;
      emit();
    },
    get backgroundColor() {
      return backgroundColor;
    },
    set backgroundColor(value) {
      backgroundColor = value;
      emit();
    },
    get name() {
      return itemName;
    },
    set name(value) {
      itemName = value;
    },
    get accessibilityInformation() {
      return undefined;
    },
    set accessibilityInformation(_value) {},
    show() {
      if (disposed) return;
      visible = true;
      emit();
    },
    hide() {
      if (disposed) return;
      visible = false;
      emit();
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      visible = false;
      bridge.send({
        type: 'statusBar',
        id,
        text: String(text === undefined || text === null ? '' : text),
        tooltip: tooltipToString(tooltip),
        command: commandToString(command),
        visible: false,
      });
    },
  };
  return item;
}

function createOutputChannel(name) {
  const channel = String(name === undefined || name === null ? 'Extension Host' : name);
  let disposed = false;
  return {
    name: channel,
    append(value) {
      if (!disposed) bridge.send({ type: 'output', channel, text: String(value) });
    },
    appendLine(value) {
      if (!disposed) bridge.send({ type: 'output', channel, text: `${value === undefined ? '' : String(value)}\n` });
    },
    replace(value) {
      if (!disposed) bridge.send({ type: 'output', channel, text: String(value) });
    },
    clear() {
      if (!disposed) bridge.send({ type: 'output', channel, text: '' });
    },
    show() {},
    hide() {},
    dispose() {
      disposed = true;
    },
  };
}

function noopDisposable() {
  return new Disposable(() => {});
}

// ---------------------------------------------------------------------------
// Configuration lookup
// ---------------------------------------------------------------------------

function lookupPath(settings, parts) {
  if (parts.length === 0) return { found: true, value: settings };
  if (!settings || typeof settings !== 'object') return { found: false, value: undefined };
  // Settings may mix flat dotted keys ("sample.greeting") and nested objects
  // ("sample": { "nested": { "flag": true } }), so try progressively shorter
  // dotted prefixes at each level.
  for (let take = parts.length; take >= 1; take--) {
    const key = parts.slice(0, take).join('.');
    if (Object.prototype.hasOwnProperty.call(settings, key)) {
      const result = lookupPath(settings[key], parts.slice(take));
      if (result.found) return result;
    }
  }
  return { found: false, value: undefined };
}

function lookupSetting(settings, fullKey) {
  if (!settings || typeof settings !== 'object') return { found: false, value: undefined };
  if (Object.prototype.hasOwnProperty.call(settings, fullKey)) {
    return { found: true, value: settings[fullKey] };
  }
  return lookupPath(settings, String(fullKey).split('.'));
}

function getConfiguration(section) {
  const prefix = section === undefined || section === null ? '' : String(section);
  const fullKey = (key) => (prefix ? `${prefix}.${key}` : String(key));
  const settingsNow = () => (bridge.getSettings ? bridge.getSettings() : {}) || {};
  return {
    get(key, defaultValue) {
      if (key === undefined || key === null || key === '') {
        if (!prefix) return settingsNow();
        const single = lookupSetting(settingsNow(), prefix);
        return single.found ? single.value : defaultValue;
      }
      const result = lookupSetting(settingsNow(), fullKey(key));
      return result.found ? result.value : defaultValue;
    },
    has(key) {
      return lookupSetting(settingsNow(), fullKey(key)).found;
    },
    inspect(key) {
      const result = lookupSetting(settingsNow(), fullKey(key));
      return {
        key: fullKey(key),
        defaultValue: undefined,
        globalValue: result.found ? result.value : undefined,
        workspaceValue: result.found ? result.value : undefined,
        workspaceFolderValue: undefined,
      };
    },
    update(key, _value, _configurationTarget) {
      if (bridge.updateSetting) {
        bridge.updateSetting(fullKey(key), _value);
      }
      return Promise.resolve();
    },
  };
}

function pathOfUriOrPath(value) {
  if (!value) return undefined;
  if (typeof value === 'string') return value;
  if (value instanceof Uri) return value.fsPath;
  if (value && typeof value.fsPath === 'string') return value.fsPath;
  if (value && value.uri instanceof Uri) return value.uri.fsPath;
  if (value && value.uri && typeof value.uri.fsPath === 'string') return value.uri.fsPath;
  if (value && typeof value.path === 'string') return value.path;
  return undefined;
}

// ---------------------------------------------------------------------------
// commands / window / workspace / languages / extensions / env
// ---------------------------------------------------------------------------

const commands = {
  registerCommand(command, callback, thisArg) {
    if (typeof command !== 'string') throw new Error('command must be a string');
    if (typeof callback !== 'function') throw new Error('command callback must be a function');
    const wrapped = (...args) => callback.apply(thisArg, args);
    const token = {};
    bridge.registerCommand(command, wrapped, token);
    return new Disposable(() => {
      bridge.unregisterCommand(command, token);
    });
  },
  executeCommand(command, ...args) {
    return Promise.resolve().then(() => bridge.executeCommand(String(command), args));
  },
  getCommands(_filterInternal) {
    return Promise.resolve(bridge.getCommands ? bridge.getCommands() : []);
  },
  registerTextEditorCommand(command, callback, thisArg) {
    return commands.registerCommand(command, async (...args) => {
      const editor = activeEditor();
      const edits = [];
      let result;
      if (editor) {
        result = await callback.call(thisArg, editor, new TextEditorEdit(edits), ...args);
      } else {
        result = await callback.call(thisArg, undefined, new TextEditorEdit(edits), ...args);
      }
      if (edits.length > 0 && editor) {
        await bridge.requestEdit(bridge.nextId(), editor.document.fileName, edits);
      }
      return result;
    });
  },
};

const window = {
  get activeTextEditor() {
    return activeEditor();
  },
  get visibleTextEditors() {
    const editor = activeEditor();
    return editor ? [editor] : [];
  },
  get state() {
    return { focused: true };
  },
  showInformationMessage(message, ..._items) {
    bridge.send({ type: 'message', level: 'info', text: String(message) });
    return Promise.resolve(undefined);
  },
  showWarningMessage(message, ..._items) {
    bridge.send({ type: 'message', level: 'warning', text: String(message) });
    return Promise.resolve(undefined);
  },
  showErrorMessage(message, ..._items) {
    bridge.send({ type: 'message', level: 'error', text: String(message) });
    return Promise.resolve(undefined);
  },
  showQuickPick(_items, _options) {
    return Promise.resolve(undefined);
  },
  showInputBox(_options, _token) {
    return Promise.resolve(undefined);
  },
  showOpenDialog(_options) {
    return Promise.resolve(undefined);
  },
  showSaveDialog(_options) {
    return Promise.resolve(undefined);
  },
  showWorkspaceFolderPick(_options) {
    return Promise.resolve(undefined);
  },
  showTextDocument(documentOrUri, _columnOrOptions) {
    const path = pathOfUriOrPath(documentOrUri);
    if (path && bridge.showDocument) {
      bridge.showDocument(path);
    }
    return Promise.resolve(activeEditor());
  },
  createStatusBarItem,
  setStatusBarMessage(text, timeoutOrThenable) {
    const item = createStatusBarItem(StatusBarAlignment.Left, 0);
    item.text = text;
    item.show();
    let hideTimer;
    const hide = () => item.dispose();
    if (typeof timeoutOrThenable === 'number') {
      hideTimer = setTimeout(hide, timeoutOrThenable);
      if (hideTimer.unref) hideTimer.unref();
    } else if (timeoutOrThenable && typeof timeoutOrThenable.then === 'function') {
      timeoutOrThenable.then(hide, hide);
    }
    return new Disposable(() => {
      clearTimeout(hideTimer);
      hide();
    });
  },
  createOutputChannel,
  createTextEditorDecorationType(_options) {
    return { key: `decoration.${Date.now()}`, dispose() {} };
  },
  registerWebviewViewProvider(_viewId, _provider, _options) {
    return noopDisposable();
  },
  registerWebviewPanelSerializer(_viewType, _serializer) {
    return noopDisposable();
  },
  registerCustomEditorProvider(_viewType, _provider, _options) {
    return noopDisposable();
  },
  registerTreeDataProvider(_viewId, _provider) {
    return noopDisposable();
  },
  createTreeView(_viewId, _options) {
    return {
      visible: true,
      selection: undefined,
      onDidChangeSelection: new EventEmitter().event,
      onDidExpandElement: new EventEmitter().event,
      onDidCollapseElement: new EventEmitter().event,
      onDidChangeVisibility: new EventEmitter().event,
      reveal() {},
      dispose() {},
    };
  },
  createTerminal(_options) {
    return {
      name: 'terminal',
      processId: Promise.resolve(undefined),
      sendText() {},
      show() {},
      hide() {},
      dispose() {},
      onDidClose: new EventEmitter().event,
    };
  },
  withProgress(_options, task) {
    const source = new CancellationTokenSource();
    return Promise.resolve().then(() => task({ report() {} }, source.token));
  },
  withScmProgress(task) {
    return Promise.resolve().then(() => task({ report() {} }));
  },
  onDidChangeActiveTextEditor: onDidChangeActiveTextEditorEmitter.event,
  onDidChangeTextEditorSelection: onDidChangeTextEditorSelectionEmitter.event,
  onDidChangeVisibleTextEditors: onDidChangeVisibleTextEditorsEmitter.event,
  onDidOpenTerminal: new EventEmitter().event,
  onDidCloseTerminal: new EventEmitter().event,
};

const workspace = {
  get rootPath() {
    const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
    return root || undefined;
  },
  get workspaceFolders() {
    const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
    if (!root) return undefined;
    return [{ uri: Uri.file(root), name: nodePath.basename(root), index: 0 }];
  },
  get name() {
    const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
    return root ? nodePath.basename(root) : undefined;
  },
  get workspaceFile() {
    return undefined;
  },
  get textDocuments() {
    return [];
  },
  getConfiguration,
  openTextDocument(uriOrPathOrOptions) {
    let path;
    let languageId = 'plaintext';
    if (typeof uriOrPathOrOptions === 'string') {
      path = uriOrPathOrOptions;
    } else if (uriOrPathOrOptions && typeof uriOrPathOrOptions === 'object') {
      if (Object.prototype.hasOwnProperty.call(uriOrPathOrOptions, 'language') && typeof uriOrPathOrOptions.content === 'string') {
        path = `untitled:${Date.now()}`;
        languageId = uriOrPathOrOptions.language || 'plaintext';
        return Promise.resolve(
          documentFromSnapshot({ path, languageId, text: uriOrPathOrOptions.content, version: 1 }) ||
            new TextDocument({ path, languageId, text: uriOrPathOrOptions.content, version: 1 })
        );
      }
      path = pathOfUriOrPath(uriOrPathOrOptions);
    }
    const snapshot = path && bridge.getDocument ? bridge.getDocument(path) : undefined;
    if (snapshot) return Promise.resolve(documentFromSnapshot(snapshot) || new TextDocument(snapshot));
    if (!path) return Promise.reject(new Error('cannot open document: no path'));
    return Promise.resolve(documentFromSnapshot({ path, languageId, text: '', version: 1 }) || new TextDocument({ path, languageId, text: '', version: 1 }));
  },
  applyEdit(edit, _token) {
    if (!edit || typeof edit.entries !== 'function') return Promise.resolve(false);
    const entries = edit.entries();
    if (!entries || entries.length === 0) return Promise.resolve(true);
    const byPath = new Map();
    for (const entry of entries) {
      const path = pathOfUriOrPath(entry.uri);
      if (!path) return Promise.resolve(false);
      if (!byPath.has(path)) byPath.set(path, []);
      byPath.get(path).push({
        start: serializePosition(entry.start),
        end: serializePosition(entry.end),
        text: String(entry.text === undefined || entry.text === null ? '' : entry.text),
      });
    }
    const promises = [];
    for (const [path, edits] of byPath) {
      promises.push(bridge.requestEdit(bridge.nextId(), path, edits));
    }
    return Promise.all(promises).then((results) => results.every((ok) => ok !== false));
  },
  saveAll(_includeUntitled) {
    return Promise.resolve(true);
  },
  asRelativePath(pathOrUri, _includeWorkspaceFolder) {
    const p = pathOfUriOrPath(pathOrUri) || '';
    const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
    if (root && p.startsWith(root)) {
      return p.slice(root.length).replace(/^[\\/]/, '');
    }
    return p;
  },
  getWorkspaceFolder(uri) {
    const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
    const p = pathOfUriOrPath(uri);
    if (!root || !p) return undefined;
    if (p !== root && !p.startsWith(root.endsWith(nodePath.sep) ? root : root + nodePath.sep)) return undefined;
    return { uri: Uri.file(root), name: nodePath.basename(root), index: 0 };
  },
  findFiles(_include, _exclude, _maxResults, _token) {
    return Promise.resolve([]);
  },
  createFileSystemWatcher(_globPattern) {
    return {
      onDidCreate: new EventEmitter().event,
      onDidChange: new EventEmitter().event,
      onDidDelete: new EventEmitter().event,
      dispose() {},
    };
  },
  registerTaskProvider() {
    return noopDisposable();
  },
  registerUriHandler() {
    return noopDisposable();
  },
  registerTextDocumentContentProvider() {
    return noopDisposable();
  },
  registerFileSystemProvider() {
    return noopDisposable();
  },
  onDidChangeConfiguration: onDidChangeConfigurationEmitter.event,
  onDidOpenTextDocument: onDidOpenTextDocumentEmitter.event,
  onDidChangeTextDocument: onDidChangeTextDocumentEmitter.event,
  onDidSaveTextDocument: onDidSaveTextDocumentEmitter.event,
  onDidCloseTextDocument: onDidCloseTextDocumentEmitter.event,
  onDidChangeWorkspaceFolders: new EventEmitter().event,
};

function diagnosticCollection(name) {
  const map = new Map();
  const keyOf = (uri) => (uri && typeof uri.toString === 'function' ? uri.toString() : String(uri));
  return {
    name,
    set(uriOrEntries, diagnostics) {
      if (Array.isArray(uriOrEntries)) {
        for (const pair of uriOrEntries) {
          if (pair && pair[0] !== undefined) map.set(keyOf(pair[0]), pair[1] || []);
        }
      } else if (uriOrEntries !== undefined) {
        map.set(keyOf(uriOrEntries), diagnostics || []);
      }
    },
    get(uri) {
      return map.get(keyOf(uri));
    },
    has(uri) {
      return map.has(keyOf(uri));
    },
    delete(uri) {
      map.delete(keyOf(uri));
    },
    clear() {
      map.clear();
    },
    forEach(callback, thisArg) {
      for (const [key, value] of map) {
        callback.call(thisArg, Uri.parse(key), value, this);
      }
    },
    dispose() {
      map.clear();
    },
  };
}

const languages = {
  registerCompletionItemProvider: () => noopDisposable(),
  registerHoverProvider: () => noopDisposable(),
  registerDefinitionProvider: () => noopDisposable(),
  registerDeclarationProvider: () => noopDisposable(),
  registerTypeDefinitionProvider: () => noopDisposable(),
  registerImplementationProvider: () => noopDisposable(),
  registerReferenceProvider: () => noopDisposable(),
  registerDocumentSymbolProvider: () => noopDisposable(),
  registerWorkspaceSymbolProvider: () => noopDisposable(),
  registerDocumentHighlightProvider: () => noopDisposable(),
  registerCodeActionsProvider: () => noopDisposable(),
  registerCodeLensProvider: () => noopDisposable(),
  registerDocumentFormattingEditProvider: () => noopDisposable(),
  registerDocumentRangeFormattingEditProvider: () => noopDisposable(),
  registerOnTypeFormattingEditProvider: () => noopDisposable(),
  registerDocumentLinkProvider: () => noopDisposable(),
  registerSelectionRangeProvider: () => noopDisposable(),
  registerCallHierarchyProvider: () => noopDisposable(),
  registerFoldingRangeProvider: () => noopDisposable(),
  registerInlayHintsProvider: () => noopDisposable(),
  registerSignatureHelpProvider: () => noopDisposable(),
  registerDocumentSemanticTokensProvider: () => noopDisposable(),
  registerDocumentRangeSemanticTokensProvider: () => noopDisposable(),
  createDiagnosticCollection: diagnosticCollection,
  setLanguageConfiguration: () => noopDisposable(),
  setTextDocumentLanguage(document, languageId) {
    if (document) document.languageId = languageId;
    return Promise.resolve(document);
  },
  match(_selector, _document) {
    return 100;
  },
  getLanguages() {
    return Promise.resolve(['plaintext']);
  },
  onDidChangeDiagnostics: new EventEmitter().event,
};

const extensions = {
  getExtension(_id) {
    return undefined;
  },
  get all() {
    return [];
  },
  onDidChange: onDidChangeExtensionsEmitter.event,
};

const env = {
  appName: 'bucode',
  appRoot: '',
  language: 'en',
  uriScheme: 'bucode',
  remoteName: undefined,
  machineId: 'bucode',
  sessionId: 'bucode-exthost',
  clipboard: {
    readText() {
      return Promise.resolve('');
    },
    writeText(_value) {
      return Promise.resolve();
    },
  },
};

const ViewColumn = {
  Active: -1,
  Beside: -2,
  One: 1,
  Two: 2,
  Three: 3,
  Four: 4,
  Five: 5,
  Six: 6,
  Seven: 7,
  Eight: 8,
  Nine: 9,
};

const EndOfLine = { LF: 2, CRLF: 1 };
const TextEditorRevealType = { Default: 0, InCenter: 1, InCenterIfOutsideViewport: 2, AtTop: 3 };
const FileType = { Unknown: 0, File: 1, Directory: 2, SymbolicLink: 64 };
const FileChangeType = { Changed: 1, Created: 2, Deleted: 3 };
const DiagnosticSeverity = { Error: 0, Warning: 1, Information: 2, Hint: 3 };
const DiagnosticTag = { Unnecessary: 1, Deprecated: 2 };
const ConfigurationTarget = { Global: 1, Workspace: 2, WorkspaceFolder: 3 };
const ProgressLocation = { SourceControl: 1, Window: 10, Notification: 15 };
const ExtensionMode = { Production: 1, Development: 2, Test: 3 };
const TextDocumentSaveReason = { Manual: 1, AfterDelay: 2, FocusOut: 3 };
const UIKind = { Desktop: 1, Web: 2 };
const ColorThemeKind = { Light: 1, Dark: 2, HighContrast: 3 };
const QuickPickItemKind = { Separator: -1, Default: 0 };

// ---------------------------------------------------------------------------
// Module exports
// ---------------------------------------------------------------------------

const api = {
  version: '1.90.0',
  commands,
  window,
  workspace,
  languages,
  extensions,
  env,
  Disposable,
  EventEmitter,
  Position,
  Range,
  Selection,
  Location,
  Uri,
  TextEdit,
  WorkspaceEdit,
  TextDocument,
  TextLine,
  TextEditor,
  TextEditorEdit,
  MarkdownString,
  CancellationError,
  CancellationTokenSource,
  StatusBarAlignment,
  ViewColumn,
  EndOfLine,
  TextEditorRevealType,
  FileType,
  FileChangeType,
  DiagnosticSeverity,
  DiagnosticTag,
  ConfigurationTarget,
  ProgressLocation,
  ExtensionMode,
  TextDocumentSaveReason,
  UIKind,
  ColorThemeKind,
  QuickPickItemKind,
};

module.exports = api;
