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
const nodeFs = require('node:fs');
const nodeFsPromises = require('node:fs/promises');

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
    getDocuments() {
      return [];
    },
    getExtensions() {
      return [];
    },
    isExtensionActive() {
      return false;
    },
    activateExtension() {
      return Promise.reject(new Error('extension host bridge is not installed'));
    },
    updateSetting() {
      return false;
    },
    showDocument() {
      return false;
    },
    registerCommand() {},
    unregisterCommand() {},
    registerProvider() {
      return 0;
    },
    unregisterProvider() {},
    executeCommand() {
      return Promise.reject(new Error('extension host bridge is not installed'));
    },
    requestEdit() {
      return Promise.resolve(false);
    },
    requestQuickPick() {
      return Promise.resolve(null);
    },
    requestInputBox() {
      return Promise.resolve(null);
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

class Diagnostic {
  constructor(range, message, severity) {
    this.range = asRange(range);
    this.message = String(message === undefined || message === null ? '' : message);
    this.severity = typeof severity === 'number' ? severity : 0;
    this.source = undefined;
    this.code = undefined;
    this.relatedInformation = undefined;
    this.tags = undefined;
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
  set(uri, edits) {
    const key = uri && typeof uri.toString === 'function' ? uri.toString() : String(uri);
    this._edits = this._edits.filter((entry) => {
      const entryKey = entry.uri && typeof entry.uri.toString === 'function' ? entry.uri.toString() : String(entry.uri);
      return entryKey !== key;
    });
    for (const edit of Array.isArray(edits) ? edits : []) {
      const r = asRange(edit.range);
      this._edits.push({ uri, start: r.start, end: r.end, text: String(edit.newText) });
    }
  }
  get(uri) {
    const key = uri && typeof uri.toString === 'function' ? uri.toString() : String(uri);
    return this._edits
      .filter((entry) => {
        const entryKey = entry.uri && typeof entry.uri.toString === 'function' ? entry.uri.toString() : String(entry.uri);
        return entryKey === key;
      })
      .map((entry) => new TextEdit(new Range(entry.start, entry.end), entry.text));
  }
  entries() {
    return this._edits.slice();
  }
  get size() {
    return this._edits.length;
  }
}

// ---------------------------------------------------------------------------
// Language feature value types
// ---------------------------------------------------------------------------

const CompletionItemKind = {
  Text: 0, Method: 1, Function: 2, Constructor: 3, Field: 4, Variable: 5, Class: 6,
  Interface: 7, Module: 8, Property: 9, Unit: 10, Value: 11, Enum: 12, Keyword: 13,
  Snippet: 14, Color: 15, File: 16, Reference: 17, Folder: 18, EnumMember: 19,
  Constant: 20, Struct: 21, Event: 22, Operator: 23, TypeParameter: 24,
};

class CompletionItem {
  constructor(label, kind) {
    this.label = String(label === undefined || label === null ? '' : label);
    this.kind = kind;
    this.detail = undefined;
    this.documentation = undefined;
    this.sortText = undefined;
    this.filterText = undefined;
    this.insertText = undefined;
    this.range = undefined;
    this.textEdit = undefined;
    this.additionalTextEdits = undefined;
    this.command = undefined;
    this.preselect = undefined;
    this.commitCharacters = undefined;
    this.keepWhitespace = undefined;
  }
}

class CompletionList {
  constructor(items, isIncomplete) {
    this.items = Array.isArray(items) ? items : [];
    this.isIncomplete = Boolean(isIncomplete);
  }
}

class Hover {
  constructor(contents, range) {
    this.contents = Array.isArray(contents) ? contents : [contents];
    this.range = range;
  }
}

class LocationLink {
  constructor(targetUri, targetRange, targetSelectionRange, originSelectionRange) {
    this.targetUri = targetUri;
    this.targetRange = targetRange;
    this.targetSelectionRange = targetSelectionRange;
    this.originSelectionRange = originSelectionRange;
  }
}

const SymbolKind = {
  File: 0, Module: 1, Namespace: 2, Package: 3, Class: 4, Method: 5, Property: 6,
  Field: 7, Constructor: 8, Enum: 9, Interface: 10, Function: 11, Variable: 12,
  Constant: 13, String: 14, Number: 15, Boolean: 16, Array: 17, Object: 18,
  Key: 19, Null: 20, EnumMember: 21, Struct: 22, Event: 23, Operator: 24,
  TypeParameter: 25,
};

class DocumentSymbol {
  constructor(name, detail, kind, range, selectionRange) {
    this.name = String(name === undefined || name === null ? '' : name);
    this.detail = detail;
    this.kind = kind;
    this.range = asRange(range);
    this.selectionRange = asRange(selectionRange);
    this.children = [];
    this.tags = undefined;
  }
}

class SymbolInformation {
  constructor(name, kind, rangeOrContainer, containerName) {
    this.name = String(name === undefined || name === null ? '' : name);
    this.kind = kind;
    if (typeof rangeOrContainer === 'string') {
      this.containerName = rangeOrContainer;
      this.location = undefined;
    } else {
      const range = asRange(rangeOrContainer);
      this.location = new Location(undefined, range);
      this.containerName = containerName;
    }
    this.tags = undefined;
  }
}

const CodeActionKind = {
  Empty: '',
  QuickFix: 'quickfix',
  Refactor: 'refactor',
  RefactorExtract: 'refactor.extract',
  RefactorInline: 'refactor.inline',
  RefactorRewrite: 'refactor.rewrite',
  Source: 'source',
  SourceOrganizeImports: 'source.organizeImports',
  SourceFixAll: 'source.fixAll',
};

class CodeAction {
  constructor(title, kind) {
    this.title = String(title === undefined || title === null ? '' : title);
    this.kind = kind;
    this.diagnostics = undefined;
    this.edit = undefined;
    this.command = undefined;
    this.isPreferred = undefined;
    this.disabled = undefined;
  }
}

class Command {
  constructor(title, command, ...args) {
    this.title = String(title === undefined || title === null ? '' : title);
    this.command = String(command === undefined || command === null ? '' : command);
    this.arguments = args.length > 0 ? args : undefined;
    this.tooltip = undefined;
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
    update(key, value, configurationTarget) {
      if (bridge.updateSetting) {
        bridge.updateSetting(fullKey(key), value, configurationTarget);
      } else {
        bridge.send({ type: 'settingUpdate', key: fullKey(key), value, target: configurationTarget });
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

const LANGUAGE_BY_EXT = {
  rs: 'rust', py: 'python', pyw: 'python', js: 'javascript', mjs: 'javascript', cjs: 'javascript',
  jsx: 'javascript', ts: 'typescript', tsx: 'typescript', json: 'json', jsonc: 'jsonc',
  toml: 'toml', yaml: 'yaml', yml: 'yaml', md: 'markdown', markdown: 'markdown', mdx: 'markdown',
  c: 'c', h: 'c', cpp: 'cpp', cc: 'cpp', cxx: 'cpp', hpp: 'cpp', hh: 'cpp', go: 'go',
  java: 'java', html: 'html', htm: 'html', css: 'css', scss: 'scss', less: 'less',
  sh: 'shellscript', bash: 'shellscript', zsh: 'shellscript', fish: 'shellscript',
  rb: 'ruby', php: 'php', sql: 'sql', lua: 'lua', cs: 'csharp', swift: 'swift',
  xml: 'xml', svg: 'xml', txt: 'plaintext', log: 'plaintext', lock: 'plaintext',
};

function languageIdForPath(path) {
  const ext = nodePath.extname(String(path || '')).slice(1).toLowerCase();
  return LANGUAGE_BY_EXT[ext] || 'plaintext';
}

function globToRegExp(pattern) {
  let text = String(pattern || '**/*').replace(/\\/g, '/').replace(/^\.?\//, '');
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
        const options = text.slice(i + 1, close).split(',').map((s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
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
    const id = String(command);
    const pathArg = (value) => pathOfUriOrPath(value);
    if (id === 'vscode.open' || id === 'vscode.openWith' || id === 'vscode.openWith.default') {
      const target = pathArg(args[0]);
      if (target && bridge.showDocument) bridge.showDocument(target);
      return Promise.resolve();
    }
    if (id === 'vscode.diff' || id === 'vscode.changes') {
      const target = pathArg(args[0]) || pathArg(args[1]);
      if (target && bridge.showDocument) bridge.showDocument(target);
      return Promise.resolve();
    }
    if (
      id === 'setContext' ||
      id.startsWith('workbench.action.') ||
      id.startsWith('vscode.') ||
      id.startsWith('editor.action.')
    ) {
      // Built-in VS Code commands extensions commonly invoke; ignore when we
      // do not have a dedicated implementation instead of reporting the
      // command as missing.
      return Promise.resolve(undefined);
    }
    return Promise.resolve().then(() => bridge.executeCommand(id, args));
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
  async showQuickPick(itemsOrThenable, options, token) {
    if (token && token.isCancellationRequested) return undefined;
    let items;
    try {
      items = await itemsOrThenable;
    } catch (err) {
      bridge.log(`showQuickPick items failed: ${err && err.message ? err.message : err}`);
      return undefined;
    }
    if (!Array.isArray(items)) return undefined;
    const rawOptions = options && typeof options === 'object' ? options : {};
    const normalized = items.map((item) => {
      if (typeof item === 'string') return { label: item };
      if (item && typeof item === 'object') {
        const out = { label: item.label !== undefined ? String(item.label) : '' };
        if (item.description !== undefined && item.description !== null) {
          out.description = String(item.description);
        }
        if (item.detail !== undefined && item.detail !== null) {
          out.detail = String(item.detail);
        }
        if (item.picked !== undefined) out.picked = Boolean(item.picked);
        return out;
      }
      return { label: String(item) };
    });
    const title = rawOptions.title;
    const placeholder =
      rawOptions.placeHolder !== undefined ? rawOptions.placeHolder : rawOptions.placeholder;
    const result = await bridge.requestQuickPick(normalized, {
      title,
      placeholder: placeholder !== undefined && placeholder !== null ? String(placeholder) : undefined,
      canPickMany: Boolean(rawOptions.canPickMany),
    });
    if (token && token.isCancellationRequested) return undefined;
    if (result === null || result === undefined) return undefined;
    if (rawOptions.canPickMany) {
      const indices = Array.isArray(result) ? result : [];
      return indices
        .map((index) => (Number.isInteger(index) ? items[index] : undefined))
        .filter((item) => item !== undefined);
    }
    const index = typeof result === 'number' ? result : -1;
    return index >= 0 && index < items.length ? items[index] : undefined;
  },
  async showInputBox(options, token) {
    if (token && token.isCancellationRequested) return undefined;
    const rawOptions = options && typeof options === 'object' ? options : {};
    const placeholder =
      rawOptions.placeHolder !== undefined ? rawOptions.placeHolder : rawOptions.placeholder;
    const value = await bridge.requestInputBox({
      title: rawOptions.title,
      prompt: rawOptions.prompt,
      placeholder: placeholder !== undefined && placeholder !== null ? String(placeholder) : undefined,
      value:
        rawOptions.value !== undefined && rawOptions.value !== null ? String(rawOptions.value) : '',
      password: Boolean(rawOptions.password),
    });
    if (token && token.isCancellationRequested) return undefined;
    if (value === null || value === undefined) return undefined;
    return typeof value === 'string' ? value : String(value);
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
    const snapshots = bridge.getDocuments ? bridge.getDocuments() : [];
    return (snapshots || [])
      .map((snapshot) => documentFromSnapshot(snapshot))
      .filter(Boolean);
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
    if (!path) return Promise.reject(new Error('cannot open document: no path'));
    const snapshot = bridge.getDocument ? bridge.getDocument(path) : undefined;
    if (snapshot) return Promise.resolve(documentFromSnapshot(snapshot) || new TextDocument(snapshot));
    languageId = languageIdForPath(path);
    try {
      const text = nodeFs.readFileSync(path, 'utf8');
      const diskSnapshot = { path, languageId, text, version: 1 };
      return Promise.resolve(documentFromSnapshot(diskSnapshot) || new TextDocument(diskSnapshot));
    } catch (_err) {
      return Promise.resolve(documentFromSnapshot({ path, languageId, text: '', version: 1 }) || new TextDocument({ path, languageId, text: '', version: 1 }));
    }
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
  findFiles(include, exclude, maxResults, _token) {
    return new Promise((resolve) => {
      const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
      if (!root) return resolve([]);
      const includes = (Array.isArray(include) ? include : [include || '**/*']).map(globToRegExp);
      let excludes = [];
      if (exclude && typeof exclude === 'object' && !Array.isArray(exclude)) {
        excludes = Object.entries(exclude)
          .filter(([, enabled]) => Boolean(enabled))
          .map(([glob]) => globToRegExp(glob));
      } else if (exclude) {
        excludes = (Array.isArray(exclude) ? exclude : [exclude]).map(globToRegExp);
      }
      const limit = typeof maxResults === 'number' && maxResults > 0 ? maxResults : 10000;
      const out = [];
      const walk = (dir) => {
        if (out.length >= limit) return;
        let entries;
        try {
          entries = nodeFs.readdirSync(dir, { withFileTypes: true });
        } catch (_err) {
          return;
        }
        entries.sort((a, b) => String(a.name).localeCompare(String(b.name)));
        for (const entry of entries) {
          if (out.length >= limit) return;
          if (entry.name === 'node_modules' || entry.name === '.git') continue;
          const full = nodePath.join(dir, entry.name);
          const rel = nodePath.relative(root, full).split(nodePath.sep).join('/');
          if (excludes.some((re) => re.test(rel))) continue;
          if (entry.isDirectory()) {
            walk(full);
          } else if (entry.isFile() || entry.isSymbolicLink()) {
            if (includes.some((re) => re.test(rel) || re.test(entry.name))) {
              out.push(Uri.file(full));
            }
          }
        }
      };
      walk(root);
      resolve(out.slice(0, limit));
    });
  },
  fs: {
    async readFile(uri) {
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.readFile requires a file URI');
      return new Uint8Array(await nodeFsPromises.readFile(path));
    },
    async writeFile(uri, content) {
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.writeFile requires a file URI');
      await nodeFsPromises.mkdir(nodePath.dirname(path), { recursive: true });
      await nodeFsPromises.writeFile(path, Buffer.from(content));
    },
    async appendFile(uri, content) {
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.appendFile requires a file URI');
      await nodeFsPromises.mkdir(nodePath.dirname(path), { recursive: true });
      await nodeFsPromises.appendFile(path, Buffer.from(content));
    },
    async stat(uri) {
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.stat requires a file URI');
      const stat = await nodeFsPromises.stat(path);
      return {
        type: stat.isDirectory() ? FileType.Directory : stat.isFile() ? FileType.File : FileType.Unknown,
        ctime: stat.ctimeMs,
        mtime: stat.mtimeMs,
        size: stat.size,
      };
    },
    async readDirectory(uri) {
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.readDirectory requires a directory URI');
      const entries = await nodeFsPromises.readdir(path, { withFileTypes: true });
      return entries
        .map((entry) => {
          let type = entry.isDirectory() ? FileType.Directory : entry.isFile() ? FileType.File : FileType.Unknown;
          if (entry.isSymbolicLink()) type |= FileType.SymbolicLink;
          return [entry.name, type];
        })
        .sort((a, b) => String(a[0]).localeCompare(String(b[0])));
    },
    async createDirectory(uri) {
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.createDirectory requires a directory URI');
      await nodeFsPromises.mkdir(path, { recursive: true });
    },
    async delete(uri, options) {
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.delete requires a file URI');
      await nodeFsPromises.rm(path, { recursive: Boolean(options && options.recursive), force: true });
    },
    async rename(source, target, options) {
      const from = pathOfUriOrPath(source);
      const to = pathOfUriOrPath(target);
      if (!from || !to) throw new Error('fs.rename requires file URIs');
      if (!(options && options.overwrite)) {
        try {
          await nodeFsPromises.access(to);
          throw new Error(`file already exists: ${to}`);
        } catch (err) {
          if (err && err.code !== 'ENOENT') throw err;
        }
      } else {
        await nodeFsPromises.rm(to, { recursive: true, force: true });
      }
      await nodeFsPromises.mkdir(nodePath.dirname(to), { recursive: true });
      await nodeFsPromises.rename(from, to);
    },
    async copy(source, target, options) {
      const from = pathOfUriOrPath(source);
      const to = pathOfUriOrPath(target);
      if (!from || !to) throw new Error('fs.copy requires file URIs');
      if (!(options && options.overwrite)) {
        try {
          await nodeFsPromises.access(to);
          throw new Error(`file already exists: ${to}`);
        } catch (err) {
          if (err && err.code !== 'ENOENT') throw err;
        }
      } else {
        await nodeFsPromises.rm(to, { recursive: true, force: true });
      }
      await nodeFsPromises.mkdir(nodePath.dirname(to), { recursive: true });
      await nodeFsPromises.cp(from, to, { recursive: true });
    },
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

function emitDiagnostics(uri, diagnostics) {
  const path = pathOfUriOrPath(uri);
  if (!path) return;
  const list = (Array.isArray(diagnostics) ? diagnostics : []).map((diag) => {
    const range = diag && diag.range ? diag.range : {};
    const start = range.start || {};
    const end = range.end || {};
    let code;
    if (diag && diag.code !== undefined && diag.code !== null) {
      if (typeof diag.code === 'object' && diag.code.value !== undefined) {
        code = String(diag.code.value);
      } else {
        code = String(diag.code);
      }
    }
    return {
      start: { line: Number(start.line) || 0, character: Number(start.character) || 0 },
      end: { line: Number(end.line) || 0, character: Number(end.character) || 0 },
      severity: diag && typeof diag.severity === 'number' ? diag.severity : 0,
      message: diag && diag.message !== undefined ? String(diag.message) : '',
      source: diag && diag.source !== undefined ? String(diag.source) : undefined,
      code,
    };
  });
  bridge.send({ type: 'diagnostics', path, diagnostics: list });
}

function diagnosticCollection(name) {
  const map = new Map();
  const paths = new Map();
  const keyOf = (uri) => (uri && typeof uri.toString === 'function' ? uri.toString() : String(uri));
  const remember = (uri) => {
    const key = keyOf(uri);
    const path = pathOfUriOrPath(uri);
    if (path) paths.set(key, path);
    return key;
  };
  return {
    name,
    set(uriOrEntries, diagnostics) {
      if (Array.isArray(uriOrEntries)) {
        for (const pair of uriOrEntries) {
          if (pair && pair[0] !== undefined) {
            const key = remember(pair[0]);
            const list = pair[1] || [];
            map.set(key, list);
            emitDiagnostics(pair[0], list);
          }
        }
      } else if (uriOrEntries !== undefined) {
        const key = remember(uriOrEntries);
        const list = diagnostics || [];
        map.set(key, list);
        emitDiagnostics(uriOrEntries, list);
      }
    },
    get(uri) {
      return map.get(keyOf(uri));
    },
    has(uri) {
      return map.has(keyOf(uri));
    },
    delete(uri) {
      const key = keyOf(uri);
      map.delete(key);
      const path = paths.get(key);
      if (path) bridge.send({ type: 'diagnostics', path, diagnostics: [] });
    },
    clear() {
      for (const [key] of Array.from(map)) {
        const path = paths.get(key);
        if (path) bridge.send({ type: 'diagnostics', path, diagnostics: [] });
      }
      map.clear();
    },
    forEach(callback, thisArg) {
      for (const [key, value] of map) {
        callback.call(thisArg, Uri.parse(key), value, this);
      }
    },
    dispose() {
      this.clear();
    },
  };
}

function registerLanguageProvider(kind, selector, provider, extra) {
  if (!provider || typeof provider !== 'object') {
    throw new Error(`${kind} provider must be an object`);
  }
  const token = bridge.registerProvider ? bridge.registerProvider(kind, selector, provider, extra || {}) : 0;
  return new Disposable(() => {
    if (bridge.unregisterProvider) bridge.unregisterProvider(kind, token);
  });
}

const languages = {
  registerCompletionItemProvider(selector, provider, ...triggerCharacters) {
    return registerLanguageProvider('completion', selector, provider, { triggerCharacters });
  },
  registerHoverProvider(selector, provider) {
    return registerLanguageProvider('hover', selector, provider, {});
  },
  registerDefinitionProvider(selector, provider) {
    return registerLanguageProvider('definition', selector, provider, {});
  },
  registerDeclarationProvider: () => noopDisposable(),
  registerTypeDefinitionProvider: () => noopDisposable(),
  registerImplementationProvider: () => noopDisposable(),
  registerReferenceProvider(selector, provider) {
    return registerLanguageProvider('references', selector, provider, {});
  },
  registerDocumentSymbolProvider(selector, provider) {
    return registerLanguageProvider('documentSymbol', selector, provider, {});
  },
  registerWorkspaceSymbolProvider(provider) {
    return registerLanguageProvider('workspaceSymbol', '*', provider, {});
  },
  registerDocumentHighlightProvider: () => noopDisposable(),
  registerCodeActionsProvider(selector, provider, metadata) {
    return registerLanguageProvider('codeAction', selector, provider, { metadata });
  },
  registerCodeLensProvider: () => noopDisposable(),
  registerDocumentFormattingEditProvider(selector, provider) {
    return registerLanguageProvider('formatting', selector, provider, {});
  },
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
  registerRenameProvider(selector, provider) {
    return registerLanguageProvider('rename', selector, provider, {});
  },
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
    return Promise.resolve(Array.from(new Set(Object.values(LANGUAGE_BY_EXT))));
  },
  onDidChangeDiagnostics: new EventEmitter().event,
};

function extensionFromMetadata(meta) {
  if (!meta) return undefined;
  const id = String(meta.id || '');
  return {
    id,
    extensionPath: meta.path,
    extensionUri: Uri.file(meta.path),
    packageJSON: meta.packageJSON || {},
    get isActive() {
      return bridge.isExtensionActive ? Boolean(bridge.isExtensionActive(id)) : Boolean(meta.active);
    },
    activate() {
      return bridge.activateExtension ? bridge.activateExtension(id) : Promise.resolve(undefined);
    },
    exports: meta.exports,
  };
}

const extensions = {
  getExtension(_id) {
    if (_id === undefined || _id === null) return undefined;
    const wanted = String(_id).toLowerCase();
    const all = bridge.getExtensions ? bridge.getExtensions() : [];
    return extensionFromMetadata(all.find((ext) => String(ext.id).toLowerCase() === wanted));
  },
  get all() {
    const all = bridge.getExtensions ? bridge.getExtensions() : [];
    return all.map(extensionFromMetadata).filter(Boolean);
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
  Diagnostic,
  CompletionItem,
  CompletionList,
  CompletionItemKind,
  Hover,
  LocationLink,
  DocumentSymbol,
  SymbolInformation,
  SymbolKind,
  CodeAction,
  CodeActionKind,
  Command,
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
