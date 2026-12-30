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
const nodeUtil = require('node:util');

// Bun's native Error.prepareStackTrace throws "First argument must be an
// Error object" for some extension-defined Error subclasses (Live Share's
// HTTP error constructors call Error.captureStackTrace while loading).
// Keep native stacks unchanged and degrade only that failing case so extension
// stack wrappers cannot abort activation.
if (typeof Bun !== 'undefined' && typeof Error.prepareStackTrace === 'function') {
  const nativePrepareStackTrace = Error.prepareStackTrace;
  Error.prepareStackTrace = function (error, frames) {
    try {
      return nativePrepareStackTrace(error, frames);
    } catch (_err) {
      return '';
    }
  };
}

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
    getSettingDefaults() {
      return {};
    },
    getSettingDefault() {
      return { found: false };
    },
    getSettingSchema() {
      return null;
    },
    getLanguageSettingDefaults() {
      return {};
    },
    getLanguageSettingDefault() {
      return { found: false };
    },
    getWorkspaceRoot() {
      return null;
    },
    languageIdForPath() {
      return undefined;
    },
    getContributedLanguageIds() {
      return [];
    },
    getEnvInfo() {
      return {};
    },
    openExternal() {
      return Promise.resolve(false);
    },
    setContext() {
      return false;
    },
    uiRequest() {
      return Promise.resolve(undefined);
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
    activateTaskProviders() {
      return Promise.resolve();
    },
    updateSetting() {
      return false;
    },
    showDocument() {
      return false;
    },
    saveDocument() {
      return Promise.resolve(false);
    },
    saveAll() {
      return Promise.resolve(false);
    },
    applyWorkspaceEdit() {
      return Promise.resolve(false);
    },
    clipboardRead() {
      return Promise.resolve('');
    },
    clipboardWrite() {
      return Promise.resolve(false);
    },
    terminalCreate() {},
    terminalSendText() {},
    terminalShow() {},
    terminalHide() {},
    terminalDispose() {},
    terminalPtyWrite() {},
    terminalPtyExit() {},
    registerCommand() {},
    unregisterCommand() {},
    executeCommand() {
      return Promise.reject(new Error('extension host bridge is not installed'));
    },
    requestEdit() {
      return Promise.resolve(false);
    },
    requestSnippet() {
      return Promise.resolve(false);
    },
    getCommands() {
      return [];
    },
    startDebugging() {
      return Promise.reject(new Error('extension host bridge is not installed'));
    },
    stopDebugging() {
      return Promise.reject(new Error('extension host bridge is not installed'));
    },
    addBreakpoints() {
      return Promise.reject(new Error('extension host bridge is not installed'));
    },
    removeBreakpoints() {
      return Promise.reject(new Error('extension host bridge is not installed'));
    },
    registerFileSystemWatcher() {
      return 0;
    },
    unregisterFileSystemWatcher() {},
    registerTreeDataProvider() {
      return true;
    },
    unregisterTreeDataProvider() {},
    registerLanguageProvider() {
      return 0;
    },
    unregisterLanguageProvider() {},
    setLanguageConfiguration() {},
    unregisterLanguageConfiguration() {},
    createWebviewPanel() {
      return 'webview-0';
    },
    registerWebviewPanel() {},
    updateWebview() {},
    postWebviewMessage() {
      return true;
    },
    revealWebview() {},
    disposeWebview() {},
    registerWebviewViewProvider() {},
    unregisterWebviewViewProvider() {},
    updateWebviewView() {},
    postWebviewViewMessage() {
      return true;
    },
    showWebviewView() {},
    registerChatParticipant() {},
    unregisterChatParticipant() {},
    registerUriHandler() {},
    unregisterUriHandler() {},
    registerWebviewPanelSerializer() {},
    unregisterWebviewPanelSerializer() {},
    registerCustomEditorProvider() {},
    unregisterCustomEditorProvider() {},
    registerTerminalProfileProvider() {},
    unregisterTerminalProfileProvider() {},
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

class ThemeIcon {
  constructor(id, color) {
    this.id = String(id);
    this.color = color;
  }
}
ThemeIcon.File = new ThemeIcon('file');
ThemeIcon.Folder = new ThemeIcon('folder');

class ThemeColor {
  constructor(id) {
    this.id = String(id);
  }
}

class SnippetString {
  constructor(value) {
    this.value = value === undefined || value === null ? '' : String(value);
  }
  appendText(value) {
    this.value += String(value).replace(/[$}\\]/g, '\\$&');
    return this;
  }
  appendTabstop(number) {
    this.value += `$${number === undefined ? 0 : number}`;
    return this;
  }
  appendPlaceholder(value, number) {
    let inner;
    if (typeof value === 'function') {
      const nested = value(new SnippetString());
      inner = nested && typeof nested.value === 'string' ? nested.value : String(nested === undefined ? '' : nested);
    } else if (value && typeof value.value === 'string') {
      inner = value.value;
    } else {
      inner = String(value).replace(/[$}\\]/g, '\\$&');
    }
    this.value += `\${${number === undefined ? 1 : number}:${inner}}`;
    return this;
  }
  appendChoice(values, number) {
    const inner = (Array.isArray(values) ? values : []).map((v) => String(v).replace(/[,}]/g, '\\$&')).join(',');
    this.value += `\${${number === undefined ? 1 : number}|${inner}|}`;
    return this;
  }
  appendVariable(name, defaultValue) {
    const inner = defaultValue === undefined ? '' : `:${String(defaultValue).replace(/[$}\\]/g, '\\$&')}`;
    this.value += `\${${name}${inner}}`;
    return this;
  }
}

const CompletionItemKind = {
  Text: 0,
  Method: 1,
  Function: 2,
  Constructor: 3,
  Field: 4,
  Variable: 5,
  Class: 6,
  Interface: 7,
  Module: 8,
  Property: 9,
  Unit: 10,
  Value: 11,
  Enum: 12,
  Keyword: 13,
  Snippet: 14,
  Color: 15,
  File: 16,
  Reference: 17,
  Folder: 18,
  EnumMember: 19,
  Constant: 20,
  Struct: 21,
  Event: 22,
  Operator: 23,
  TypeParameter: 24,
  User: 25,
  Issue: 26,
};

const CompletionItemTag = { Deprecated: 1 };
const CompletionTriggerKind = { Invoke: 0, TriggerCharacter: 1, TriggerForIncompleteCompletions: 2 };
const InlineCompletionTriggerKind = { Invoke: 0, Automatic: 1 };
const InsertTextRules = {
  KeepWhitespace: 1,
  InsertAsSnippet: 4,
};

class CompletionItem {
  constructor(label, kind) {
    if (label && typeof label === 'object') {
      this.label = String(label.label === undefined ? '' : label.label);
    } else {
      this.label = label === undefined || label === null ? '' : String(label);
    }
    this.kind = kind;
    this.id = undefined;
    this.label2 = undefined;
    this.description = undefined;
    this.detail = undefined;
    this.documentation = undefined;
    this.tags = undefined;
    this.sortText = undefined;
    this.filterText = undefined;
    this.insertText = undefined;
    this.range = undefined;
    this.textEdit = undefined;
    this.additionalTextEdits = undefined;
    this.commitCharacters = undefined;
    this.command = undefined;
    this.preselect = undefined;
  }
}

class CompletionList {
  constructor(items, isIncomplete) {
    this.items = Array.isArray(items) ? items : [];
    this.isIncomplete = Boolean(isIncomplete);
  }
}

class InlineCompletionItem {
  constructor(insertText, range, command) {
    this.insertText = insertText;
    this.filterText = undefined;
    this.range = range;
    this.command = command;
    this.completeBracketPairs = undefined;
  }
}

class InlineCompletionList {
  constructor(items) {
    this.items = Array.isArray(items) ? items : [];
  }
}

class Hover {
  constructor(contents, range) {
    this.contents = Array.isArray(contents) ? contents : contents === undefined ? [] : [contents];
    this.range = range;
  }
}

const SymbolKind = {
  File: 0,
  Module: 1,
  Namespace: 2,
  Package: 3,
  Class: 4,
  Method: 5,
  Property: 6,
  Field: 7,
  Constructor: 8,
  Enum: 9,
  Interface: 10,
  Function: 11,
  Variable: 12,
  Constant: 13,
  String: 14,
  Number: 15,
  Boolean: 16,
  Array: 17,
  Object: 18,
  Key: 19,
  Null: 20,
  EnumMember: 21,
  Struct: 22,
  Event: 23,
  Operator: 24,
  TypeParameter: 25,
};

const SymbolTag = { Deprecated: 1 };

class DocumentSymbol {
  constructor(name, detail, kind, range, selectionRange) {
    this.name = String(name);
    this.detail = detail;
    this.kind = kind;
    this.range = asRange(range);
    this.selectionRange = asRange(selectionRange);
    this.tags = undefined;
    this.children = undefined;
  }
}

class SymbolInformation {
  constructor(name, kind, containerNameOrRange, locationOrUri, locationOrRange) {
    this.name = String(name);
    this.kind = kind;
    if (typeof containerNameOrRange === 'string') {
      this.containerName = containerNameOrRange;
      this.location = locationOrUri;
    } else {
      const range = containerNameOrRange;
      this.location = new Location(asUriOrParse(locationOrRange || locationOrUri), range);
    }
    this.tags = undefined;
  }
}

const CodeActionKind = (() => {
  const make = (value) => {
    const kind = {
      value,
      append(suffix) {
        return make(value ? `${value}.${suffix}` : String(suffix));
      },
      prepend(prefix) {
        return make(prefix ? `${prefix}.${value}` : value);
      },
      contains(other) {
        const value2 = other && typeof other === 'object' ? other.value : String(other || '');
        return value === value2 || (value !== '' && value2.startsWith(`${value}.`));
      },
      intersects(other) {
        const value2 = other && typeof other === 'object' ? other.value : String(other || '');
        return value === value2 || value.startsWith(`${value2}.`) || value2.startsWith(`${value}.`);
      },
      toString() {
        return value;
      },
    };
    kind[Symbol.toPrimitive] = () => value;
    return kind;
  };
  return {
    Empty: make(''),
    QuickFix: make('quickfix'),
    Refactor: make('refactor'),
    RefactorExtract: make('refactor.extract'),
    RefactorInline: make('refactor.inline'),
    RefactorRewrite: make('refactor.rewrite'),
    Source: make('source'),
    SourceOrganizeImports: make('source.organizeImports'),
    SourceFixAll: make('source.fixAll'),
    Notebook: make('notebook'),
  };
})();

const CodeActionTriggerKind = { Invoke: 1, Automatic: 2 };

class CodeAction {
  constructor(title, kind) {
    this.title = String(title);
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
    this.title = String(title);
    this.command = String(command);
    if (arguments.length > 2) this.arguments = args;
    else this.arguments = undefined;
  }
}

class RelativePattern {
  constructor(base, pattern) {
    this.baseUri = base && base.uri ? base.uri : base;
    this.base = this.baseUri;
    this.pattern = String(pattern);
  }
}

class FileSystemError extends Error {
  constructor(messageOrUri, code) {
    let message = messageOrUri;
    if (messageOrUri && typeof messageOrUri === 'object' && typeof messageOrUri.fsPath === 'string') {
      message = messageOrUri.fsPath;
    }
    super(String(message === undefined || message === null ? 'File system error' : message));
    this.name = 'FileSystemError';
    this.code = code || 'Unknown';
  }
  static FileNotFound(message) {
    return new FileSystemError(message, 'FileNotFound');
  }
  static FileExists(message) {
    return new FileSystemError(message, 'FileExists');
  }
  static FileNotADirectory(message) {
    return new FileSystemError(message, 'FileNotADirectory');
  }
  static FileIsADirectory(message) {
    return new FileSystemError(message, 'FileIsADirectory');
  }
  static NoPermissions(message) {
    return new FileSystemError(message, 'NoPermissions');
  }
  static Unavailable(message) {
    return new FileSystemError(message, 'Unavailable');
  }
}

function toFileSystemError(err) {
  if (err instanceof FileSystemError) return err;
  const code = err && typeof err.code === 'string' ? err.code : '';
  let fsCode = 'Unknown';
  if (code === 'ENOENT') fsCode = 'FileNotFound';
  else if (code === 'EEXIST' || code === 'ENOTEMPTY') fsCode = 'FileExists';
  else if (code === 'ENOTDIR') fsCode = 'FileNotADirectory';
  else if (code === 'EISDIR') fsCode = 'FileIsADirectory';
  else if (code === 'EACCES' || code === 'EPERM') fsCode = 'NoPermissions';
  else if (code === 'ENOSPC' || code === 'EROFS' || code === 'EIO') fsCode = 'Unavailable';
  const message = err && typeof err.message === 'string' ? err.message : String(err);
  return new FileSystemError(message, fsCode);
}

function wrapFileSystemApi(api) {
  const wrapped = {};
  for (const [name, value] of Object.entries(api)) {
    if (typeof value !== 'function') {
      wrapped[name] = value;
      continue;
    }
    wrapped[name] = function wrappedFileSystemCall(...args) {
      try {
        const result = value.apply(this, args);
        if (result && typeof result.then === 'function') {
          return result.catch((err) => {
            throw toFileSystemError(err);
          });
        }
        return result;
      } catch (err) {
        throw toFileSystemError(err);
      }
    };
  }
  return wrapped;
}

const LogLevel = { Off: 0, Trace: 1, Debug: 2, Info: 3, Warning: 4, Error: 5 };

class DocumentHighlight {
  constructor(range, kind) {
    this.range = asRange(range);
    this.kind = kind;
  }
}
const DocumentHighlightKind = { Text: 0, Read: 1, Write: 2 };

class FoldingRange {
  constructor(start, end, kind) {
    this.start = start;
    this.end = end;
    this.kind = kind;
  }
}
const FoldingRangeKind = { Comment: 1, Imports: 2, Region: 3 };

class SelectionRange {
  constructor(range, parent) {
    this.range = asRange(range);
    this.parent = parent;
  }
}

class InlayHintLabelPart {
  constructor(value) {
    this.value = value;
    this.tooltip = undefined;
    this.location = undefined;
    this.command = undefined;
  }
}

class InlineValueText {
  constructor(range, text) {
    this.range = asRange(range);
    this.text = String(text === undefined || text === null ? '' : text);
  }
}

class InlineValueVariableLookup {
  constructor(range, variableName, caseSensitiveLookup) {
    this.range = asRange(range);
    this.variableName =
      variableName === undefined || variableName === null ? undefined : String(variableName);
    this.caseSensitiveLookup =
      caseSensitiveLookup === undefined || caseSensitiveLookup === null
        ? true
        : Boolean(caseSensitiveLookup);
  }
}

class InlineValueEvaluatableExpression {
  constructor(range, expression) {
    this.range = asRange(range);
    this.expression =
      expression === undefined || expression === null ? undefined : String(expression);
  }
}

class InlayHint {
  constructor(position, label, kind) {
    this.position = asPosition(position);
    this.label = label;
    this.kind = kind;
    this.tooltip = undefined;
    this.paddingLeft = undefined;
    this.paddingRight = undefined;
    this.command = undefined;
    this.textEdits = undefined;
  }
}
const InlayHintKind = { Type: 1, Parameter: 2 };

class DocumentLink {
  constructor(range, target) {
    this.range = asRange(range);
    this.target = target;
    this.tooltip = undefined;
  }
}

class CodeLens {
  constructor(range, command) {
    this.range = asRange(range);
    this.command = command;
  }
  get isResolved() {
    return this.command !== undefined;
  }
  set isResolved(_value) {
    // Read-only in the public API; assignment is tolerated for old extensions.
  }
}

class Color {
  constructor(red, green, blue, alpha) {
    this.red = Number(red);
    this.green = Number(green);
    this.blue = Number(blue);
    this.alpha = Number(alpha);
  }
}

class ColorInformation {
  constructor(range, color) {
    this.range = asRange(range);
    this.color = color;
  }
}

class ColorPresentation {
  constructor(label) {
    this.label = label;
    this.textEdit = undefined;
    this.additionalTextEdits = undefined;
  }
}

class SemanticTokensLegend {
  constructor(tokenTypes, tokenModifiers) {
    this.tokenTypes = Array.isArray(tokenTypes) ? tokenTypes.slice() : [];
    this.tokenModifiers = Array.isArray(tokenModifiers) ? tokenModifiers.slice() : [];
  }
}

class SemanticTokens {
  constructor(data, resultId) {
    this.data = data instanceof Uint32Array ? data : Uint32Array.from(data || []);
    this.resultId = resultId;
  }
}

class SemanticTokensEdit {
  constructor(start, deleteCount, data) {
    this.start = start;
    this.deleteCount = deleteCount;
    this.data = data === undefined ? undefined : new Uint32Array(data);
  }
}

class SemanticTokensEdits {
  constructor(edits, resultId) {
    this.edits = Array.isArray(edits) ? edits : [];
    this.resultId = resultId;
  }
}

class SemanticTokensBuilder {
  constructor(legendOrPreviousResultId, maybeLegend) {
    if (typeof legendOrPreviousResultId === 'string') {
      this.legend = maybeLegend;
      this.previousResultId = legendOrPreviousResultId;
    } else {
      this.legend = legendOrPreviousResultId;
    }
    this._tokens = [];
  }
  push(lineOrRange, charOrType, length, tokenType, tokenModifiers) {
    if (typeof lineOrRange === 'object' && lineOrRange !== null) {
      const range = asRange(lineOrRange);
      if (range.start.line !== range.end.line) {
        throw new Error('`range` cannot span multiple lines');
      }
      let kind = charOrType;
      let modifiers = length;
      const legend = this.legend || { tokenTypes: [], tokenModifiers: [] };
      if (typeof kind === 'string') {
        const idx = Array.isArray(legend.tokenTypes) ? legend.tokenTypes.indexOf(kind) : -1;
        kind = idx >= 0 ? idx : 0;
      }
      let modifierBits = 0;
      if (Array.isArray(modifiers)) {
        const names = Array.isArray(legend.tokenModifiers) ? legend.tokenModifiers : [];
        for (const name of modifiers) {
          const bit = names.indexOf(name);
          if (bit >= 0 && bit < 32) modifierBits |= 1 << bit;
        }
      } else if (typeof modifiers === 'number') {
        modifierBits = modifiers;
      }
      this._tokens.push({
        line: range.start.line,
        char: range.start.character,
        length: Math.max(0, range.end.character - range.start.character),
        type: Number(kind) || 0,
        modifiers: modifierBits,
      });
      return this;
    }
    const legend = this.legend || { tokenTypes: [], tokenModifiers: [] };
    let type = tokenType;
    if (typeof type === 'string') {
      const idx = Array.isArray(legend.tokenTypes) ? legend.tokenTypes.indexOf(type) : -1;
      type = idx >= 0 ? idx : 0;
    }
    let modifierBits = 0;
    if (Array.isArray(tokenModifiers)) {
      const names = Array.isArray(legend.tokenModifiers) ? legend.tokenModifiers : [];
      for (const name of tokenModifiers) {
        const bit = names.indexOf(name);
        if (bit >= 0 && bit < 32) modifierBits |= 1 << bit;
      }
    } else if (typeof tokenModifiers === 'number') {
      modifierBits = tokenModifiers;
    }
    this._tokens.push({
      line: Number(lineOrRange) || 0,
      char: Number(charOrType) || 0,
      length: Math.max(0, Number(length) || 0),
      type: Number(type) || 0,
      modifiers: modifierBits,
    });
    return this;
  }
  build(resultId) {
    const sorted = this._tokens.slice().sort((a, b) => (a.line - b.line) || (a.char - b.char));
    const data = [];
    let prevLine = 0;
    let prevChar = 0;
    for (const token of sorted) {
      const deltaLine = token.line - prevLine;
      const deltaChar = deltaLine === 0 ? token.char - prevChar : token.char;
      data.push(deltaLine, deltaChar, token.length, token.type, token.modifiers);
      prevLine = token.line;
      prevChar = token.char;
    }
    return new SemanticTokens(Uint32Array.from(data), resultId);
  }
}

class LinkedEditingRanges {
  constructor(ranges, wordPattern) {
    this.ranges = Array.isArray(ranges) ? ranges.map((range) => asRange(range)) : [];
    this.wordPattern = wordPattern;
  }
}

class CallHierarchyIncomingCall {
  constructor(item, fromRanges) {
    this.from = item;
    this.fromRanges = Array.isArray(fromRanges) ? fromRanges.map((range) => asRange(range)) : [];
  }
}

class CallHierarchyOutgoingCall {
  constructor(item, fromRanges) {
    this.to = item;
    this.fromRanges = Array.isArray(fromRanges) ? fromRanges.map((range) => asRange(range)) : [];
  }
}

const SignatureHelpTriggerKind = { Invoke: 1, TriggerCharacter: 2, ContentChange: 3 };

class ParameterInformation {
  constructor(label, documentation) {
    if (Array.isArray(label)) {
      this.label = [Number(label[0]) || 0, Number(label[1]) || 0];
    } else {
      this.label = label === undefined || label === null ? '' : String(label);
    }
    if (documentation !== undefined) this.documentation = documentation;
  }
}

class SignatureInformation {
  constructor(label, documentation) {
    this.label = label;
    this.documentation = documentation;
    this.parameters = [];
    this.activeParameter = undefined;
  }
}

class SignatureHelp {
  constructor() {
    this.signatures = [];
    this.activeSignature = 0;
    this.activeParameter = 0;
  }
}

class CallHierarchyItem {
  constructor(kind, name, detail, uri, range, selectionRange) {
    this.kind = kind;
    this.name = name;
    this.detail = detail;
    this.uri = uri;
    this.range = asRange(range);
    this.selectionRange = asRange(selectionRange);
    this.tags = undefined;
  }
}

// Referenced by vscode-languageclient as a superclass even when an extension
// only uses call hierarchy, so it must exist as a real constructor.
class TelemetryTrustedValue {
  constructor(value) {
    this.value = value;
  }
}

class TypeHierarchyItem {
  constructor(kind, name, detail, uri, range, selectionRange) {
    this.kind = kind;
    this.name = name;
    this.detail = detail;
    this.uri = uri;
    this.range = asRange(range);
    this.selectionRange = asRange(selectionRange);
    this.tags = undefined;
    this.data = undefined;
  }
}

class DocumentDropOrPasteEditKind {
  constructor(value) {
    this.value = typeof value === 'string' ? value : '';
  }

  append(...parts) {
    const normalized = parts
      .filter((part) => typeof part === 'string' && part.length > 0)
      .flatMap((part) => part.split('.'))
      .filter((part) => part.length > 0);
    return new DocumentDropOrPasteEditKind(
      [this.value, ...normalized].filter((part) => part.length > 0).join('.')
    );
  }

  intersects(other) {
    if (!(other instanceof DocumentDropOrPasteEditKind)) return false;
    const thisParts = this.value.split('.');
    const otherParts = other.value.split('.');
    return (
      thisParts.every((part, index) => otherParts[index] === part) ||
      otherParts.every((part, index) => thisParts[index] === part)
    );
  }

  contains(other) {
    if (!(other instanceof DocumentDropOrPasteEditKind)) return false;
    const thisParts = this.value.split('.');
    const otherParts = other.value.split('.');
    return (
      thisParts.length <= otherParts.length &&
      thisParts.every((part, index) => otherParts[index] === part)
    );
  }
}

DocumentDropOrPasteEditKind.Empty = new DocumentDropOrPasteEditKind('');
DocumentDropOrPasteEditKind.Text = new DocumentDropOrPasteEditKind('text');
DocumentDropOrPasteEditKind.TextUpdateImports = new DocumentDropOrPasteEditKind('text.updateImports');

class DocumentDropEdit {
  constructor(insertText, title, kind) {
    this.insertText = insertText;
    this.title = title;
    this.kind = kind;
    this.additionalEdit = undefined;
    this.yieldTo = undefined;
  }
}

class DocumentPasteEdit {
  constructor(insertText, title, kind) {
    this.insertText = insertText;
    this.title = title;
    this.kind = kind;
    this.additionalEdit = undefined;
    this.yieldTo = undefined;
  }
}

class ShellQuotedString {
  constructor(value, quoting) {
    this.value = value;
    this.quoting = quoting;
  }
}

class ShellExecution {
  constructor(commandLineOrCommand, argsOrOptions, options) {
    this.commandLine = undefined;
    this.command = undefined;
    this.args = undefined;
    this.options = {};
    if (typeof commandLineOrCommand === 'string' || commandLineOrCommand instanceof ShellQuotedString) {
      if (Array.isArray(argsOrOptions) || typeof argsOrOptions === 'string') {
        this.command = commandLineOrCommand;
        const normalizeArg = (arg) => {
          if (arg instanceof ShellQuotedString) return arg;
          if (arg && typeof arg === 'object' && arg.value !== undefined) {
            return new ShellQuotedString(String(arg.value), arg.quoting);
          }
          return String(arg);
        };
        this.args = Array.isArray(argsOrOptions)
          ? argsOrOptions.map(normalizeArg)
          : [String(argsOrOptions)];
        this.options = options && typeof options === 'object' ? options : {};
      } else if (commandLineOrCommand instanceof ShellQuotedString) {
        this.command = commandLineOrCommand;
        this.args = [];
        this.options =
          argsOrOptions && typeof argsOrOptions === 'object' && !Array.isArray(argsOrOptions)
            ? argsOrOptions
            : {};
      } else {
        this.commandLine = commandLineOrCommand;
        this.options =
          argsOrOptions && typeof argsOrOptions === 'object' && !Array.isArray(argsOrOptions)
            ? argsOrOptions
            : {};
      }
    } else if (commandLineOrCommand && typeof commandLineOrCommand === 'object') {
      if (commandLineOrCommand.value !== undefined) {
        this.commandLine = String(commandLineOrCommand.value);
      }
      this.options =
        argsOrOptions && typeof argsOrOptions === 'object' && !Array.isArray(argsOrOptions)
          ? argsOrOptions
          : {};
    }
  }
}

class ProcessExecution {
  constructor(processOrCommand, argsOrOptions, options) {
    if (typeof processOrCommand === 'string') {
      this.process = processOrCommand;
      if (Array.isArray(argsOrOptions)) {
        this.args = argsOrOptions.map((arg) => String(arg));
        this.options = options && typeof options === 'object' ? options : {};
      } else {
        this.args = [];
        this.options =
          argsOrOptions && typeof argsOrOptions === 'object' ? argsOrOptions : {};
      }
    } else if (processOrCommand && typeof processOrCommand === 'object') {
      this.process = processOrCommand.value !== undefined ? String(processOrCommand.value) : String(processOrCommand);
      this.args = Array.isArray(argsOrOptions) ? argsOrOptions.map((arg) => String(arg)) : [];
      this.options = options && typeof options === 'object' ? options : {};
    }
  }
}

class CustomExecution {
  constructor(callback) {
    this.callback = callback;
  }
}

const TaskScope = { Global: 1, Workspace: 2 };
const ShellQuoting = { Escape: 1, Strong: 2, Weak: 3 };

function normalizeTaskMatchers(value) {
  if (value === undefined || value === null) return [];
  const list = Array.isArray(value) ? value : [value];
  return list
    .filter((v) => v !== undefined && v !== null)
    .map((v) => (typeof v === 'string' || (typeof v === 'object' && !Array.isArray(v)) ? v : String(v)));
}

class TaskGroup {
  constructor(id, label) {
    this.id = id;
    this.isDefault = false;
    this._label = label;
  }
}
TaskGroup.Clean = new TaskGroup('clean', 'Clean');
TaskGroup.Build = new TaskGroup('build', 'Build');
TaskGroup.Rebuild = new TaskGroup('rebuild', 'Rebuild');
TaskGroup.Test = new TaskGroup('test', 'Test');

class Task {
  constructor(taskDefinition, scope, name, source, execution, problemMatchers) {
    let taskName = name;
    let taskSource = source;
    let taskExecution = execution;
    let matchers = problemMatchers;
    let taskScope = scope;
    if (typeof scope === 'string') {
      // Deprecated signature: (definition, name, source, execution, problemMatchers)
      taskName = scope;
      taskSource = name;
      taskExecution = source;
      matchers = execution;
      taskScope = TaskScope.Workspace;
    }
    this.definition = taskDefinition || {};
    this.scope = taskScope;
    this.name = typeof taskName === 'string' ? taskName : String(taskName === undefined || taskName === null ? '' : taskName);
    this.source = typeof taskSource === 'string' ? taskSource : String(taskSource === undefined || taskSource === null ? '' : taskSource);
    this.execution = taskExecution;
    this.problemMatchers = normalizeTaskMatchers(matchers);
    this.isBackground = false;
    this.detail = undefined;
    this.presentationOptions = {};
    this.group = undefined;
    this.runOptions = { reevaluateOnRerun: true };
  }
}

class DebugAdapterExecutable {
  constructor(command, argsOrOptions, options) {
    this.command = command;
    if (Array.isArray(argsOrOptions)) {
      this.args = argsOrOptions;
      this.options = options;
    } else {
      this.args = [];
      this.options = argsOrOptions;
    }
  }
}

class DebugAdapterServer {
  constructor(port, host) {
    this.port = port;
    this.host = host;
  }
}

class DebugAdapterInlineImplementation {
  constructor(implementation) {
    this.implementation = implementation;
  }
}


class TreeItem {
  constructor(label, collapsibleState) {
    if (label && typeof label === 'object' && typeof label.label === 'string') {
      this.label = label;
    } else {
      this.label = label === undefined || label === null ? '' : String(label);
    }
    this.collapsibleState =
      typeof collapsibleState === 'number' ? collapsibleState : TreeItemCollapsibleState.None;
    this.id = undefined;
    this.iconPath = undefined;
    this.description = undefined;
    this.resourceUri = undefined;
    this.tooltip = undefined;
    this.command = undefined;
    this.contextValue = undefined;
  }
}

const TestRunProfileKind = { Run: 1, Debug: 2, Coverage: 3 };

class TestTag {
  constructor(id) {
    this.id = String(id);
  }
  static make(id) {
    return new TestTag(id);
  }
}

class TestItemCollection {
  constructor(owner) {
    this._owner = owner;
    this._items = new Map();
  }
  get size() {
    return this._items.size;
  }
  get(id) {
    return this._items.get(String(id));
  }
  add(item) {
    if (!item || item.id === undefined || item.id === null) return;
    const id = String(item.id);
    const previous = this._items.get(id);
    if (previous && previous !== item) previous.parent = undefined;
    this._items.set(id, item);
    item.parent = this._owner;
  }
  delete(id) {
    const key = String(id);
    const item = this._items.get(key);
    if (!item) return;
    item.parent = undefined;
    this._items.delete(key);
  }
  replace(items) {
    for (const item of this._items.values()) item.parent = undefined;
    this._items.clear();
    if (!items) return;
    for (const item of items) this.add(item);
  }
  forEach(callback, thisArg) {
    for (const item of this._items.values()) {
      callback.call(thisArg, item, this);
    }
  }
  [Symbol.iterator]() {
    return this._items.values();
  }
}

class TestItem {
  constructor(id, label, uri) {
    this.id = String(id);
    this.label = label === undefined || label === null ? '' : String(label);
    this.uri = uri;
    this.children = new TestItemCollection(this);
    this.parent = undefined;
    this.tags = [];
    this.canResolveChildren = false;
    this.busy = false;
    this.description = undefined;
    this.sortText = undefined;
    this.range = undefined;
    this.error = undefined;
  }
}

class TestRunRequest {
  constructor(include, exclude, profile, continuous) {
    this.include = include;
    this.exclude = exclude;
    this.profile = profile;
    this.continuous = Boolean(continuous);
  }
}

class TestMessage {
  constructor(message) {
    this.message = String(message === undefined || message === null ? '' : message);
    this.expectedOutput = undefined;
    this.actualOutput = undefined;
    this.location = undefined;
    this.contextValue = undefined;
  }
  static diff(message, expected, actual) {
    const out = new TestMessage(message);
    out.expectedOutput = expected;
    out.actualOutput = actual;
    return out;
  }
}

class TestRunProfile {
  constructor(label, kind, runHandler, isDefault, tag, supportsContinuousRun) {
    this.label = String(label === undefined || label === null ? '' : label);
    this.kind = typeof kind === 'number' ? kind : TestRunProfileKind.Run;
    this.runHandler = runHandler;
    this.isDefault = Boolean(isDefault);
    this.tag = tag;
    this.supportsContinuousRun = Boolean(supportsContinuousRun);
    this.configureHandler = undefined;
    this.loadDetailedCoverage = undefined;
    this._disposed = false;
  }
  dispose() {
    this._disposed = true;
    if (typeof this._onDispose === 'function') this._onDispose();
  }
}

class TestRun {
  constructor(name, persist, request) {
    this.name = String(name === undefined || name === null ? '' : name);
    this.isPersisted = Boolean(persist);
    this.request = request;
    this.coverage = [];
    const tokenSource = new CancellationTokenSource();
    this.token = tokenSource.token;
    this._tokenSource = tokenSource;
    this._ended = false;
    this._output = '';
  }
  get output() {
    return this._output;
  }
  appendOutput(output, _location, _test) {
    if (output !== undefined && output !== null) this._output += String(output);
  }
  appendOutputWithLocation(output, location, test) {
    this.appendOutput(output, location, test);
  }
  started(_test) {}
  skipped(_test) {}
  failed(_test, _message, _duration) {}
  errored(_test, _message, _duration) {}
  passed(_test, _duration) {}
  addCoverage(fileCoverage) {
    if (fileCoverage) this.coverage.push(fileCoverage);
  }
  end() {
    if (this._ended) return;
    this._ended = true;
    this._tokenSource.dispose();
  }
}

class TestCoverageCount {
  constructor(covered, total) {
    this.covered = Number(covered) || 0;
    this.total = Number(total) || 0;
  }
}

class StatementCoverage {
  constructor(executed, location, branches) {
    this.executed = executed;
    this.location = location;
    this.branches = Array.isArray(branches) ? branches : [];
  }
}

class BranchCoverage {
  constructor(executed, location, label) {
    this.executed = executed;
    this.location = location;
    this.label = label;
  }
}

class DeclarationCoverage {
  constructor(name, executed, location) {
    this.name = name;
    this.executed = executed;
    this.location = location;
  }
}

class FileCoverage {
  constructor(uri, statementCoverage, branchCoverage, declarationCoverage) {
    this.uri = uri;
    this.statementCoverage = statementCoverage;
    this.branchCoverage = branchCoverage;
    this.declarationCoverage = declarationCoverage;
  }
}

class TestController {
  constructor(id, label) {
    this.id = String(id);
    this.label = String(label === undefined || label === null ? '' : label);
    this.items = new TestItemCollection();
    this.resolveHandler = undefined;
    this.refreshHandler = undefined;
    this._profiles = new Set();
    this._disposed = false;
  }
  createRunProfile(label, kind, runHandler, isDefault, tag, supportsContinuousRun) {
    const profile = new TestRunProfile(
      label,
      kind,
      runHandler,
      isDefault,
      tag,
      supportsContinuousRun
    );
    this._profiles.add(profile);
    profile._onDispose = () => this._profiles.delete(profile);
    return profile;
  }
  createTestItem(id, label, uri) {
    return new TestItem(id, label, uri);
  }
  createTestRun(request, name, persist) {
    return new TestRun(name, persist, request);
  }
  invalidateTestResults(_items) {}
  dispose() {
    if (this._disposed) return;
    this._disposed = true;
    this.items.replace([]);
    for (const profile of Array.from(this._profiles)) profile.dispose();
    this._profiles.clear();
  }
}

const onDidChangeTestResultsEmitter = new EventEmitter();

const tests = {
  createTestController(id, label) {
    return new TestController(id, label);
  },
  onDidChangeTestResults: onDidChangeTestResultsEmitter.event,
  get testResults() {
    return [];
  },
};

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

class DiagnosticRelatedInformation {
  constructor(location, message) {
    this.location = location;
    this.message = String(message === undefined || message === null ? '' : message);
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
  static setEndOfLine(eol) {
    const edit = new TextEdit(new Range(0, 0, 0, 0), '');
    edit.newEol = eol;
    return edit;
  }
}

class SnippetTextEdit {
  constructor(range, snippet) {
    this.range = asRange(range);
    this.snippet = snippet;
    this.keepWhitespace = false;
    this.annotationId = undefined;
  }
  static replace(range, snippet) {
    return new SnippetTextEdit(range, snippet);
  }
  static insert(position, snippet) {
    const p = asPosition(position);
    return new SnippetTextEdit(new Range(p, p), snippet);
  }
}

class DataTransferItem {
  constructor(value) {
    this.value = value;
  }
  asString() {
    if (typeof this.value === 'string') return Promise.resolve(this.value);
    try {
      return Promise.resolve(JSON.stringify(this.value));
    } catch (err) {
      return Promise.reject(err);
    }
  }
  asFile() {
    if (this.value && typeof this.value === 'object' && typeof this.value.data === 'function') {
      return this.value;
    }
    return undefined;
  }
}

class DataTransfer {
  constructor() {
    this._items = new Map();
  }
  get(mimeType) {
    return this._items.get(String(mimeType === undefined || mimeType === null ? '' : mimeType).toLowerCase());
  }
  set(mimeType, value) {
    const key = String(mimeType === undefined || mimeType === null ? '' : mimeType).toLowerCase();
    if (value === undefined || value === null) this._items.delete(key);
    else this._items.set(key, value instanceof DataTransferItem ? value : new DataTransferItem(value));
  }
  forEach(callbackfn, thisArg) {
    for (const [mimeType, item] of this._items) {
      callbackfn.call(thisArg, item, mimeType, this);
    }
  }
  [Symbol.iterator]() {
    return this._items.entries();
  }
}

function withUriSchemes(operation, values) {
  const schemes = [];
  for (const value of values) {
    if (value && typeof value === 'object' && typeof value.scheme === 'string') {
      schemes.push(value.scheme);
    }
  }
  if (schemes.length > 0) {
    Object.defineProperty(operation, '_uriSchemes', {
      value: schemes,
      enumerable: false,
      configurable: false,
      writable: false,
    });
  }
  return operation;
}

class WorkspaceEdit {
  constructor() {
    this._edits = [];
    this._fileOps = [];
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
    if (!Array.isArray(edits)) return;
    for (const edit of edits) {
      if (!edit || typeof edit !== 'object') continue;
      let range = edit.range;
      if (!range && edit.insert !== undefined) range = new Range(edit.insert, edit.insert);
      if (!range && edit.replace !== undefined) range = edit.replace;
      if (!range) continue;
      const r = asRange(range);
      const entry = {
        uri,
        start: r.start,
        end: r.end,
        text: String(edit.newText === undefined || edit.newText === null ? '' : edit.newText),
      };
      if (edit.newEol !== undefined) entry.newEol = edit.newEol;
      this._edits.push(entry);
    }
  }
  createFile(uri, options) {
    const opts = options && typeof options === 'object' ? options : {};
    this._fileOps.push(
      withUriSchemes(
        {
          kind: 'create',
          path: pathOfUriOrPath(uri),
          overwrite: !!opts.overwrite,
          ignoreIfExists: !!opts.ignoreIfExists,
        },
        [uri]
      )
    );
  }
  deleteFile(uri, options) {
    const opts = options && typeof options === 'object' ? options : {};
    this._fileOps.push(
      withUriSchemes(
        {
          kind: 'delete',
          path: pathOfUriOrPath(uri),
          recursive: !!opts.recursive,
          ignoreIfNotExists: !!opts.ignoreIfNotExists,
        },
        [uri]
      )
    );
  }
  renameFile(oldUri, newUri, options) {
    const opts = options && typeof options === 'object' ? options : {};
    this._fileOps.push(
      withUriSchemes(
        {
          kind: 'rename',
          oldPath: pathOfUriOrPath(oldUri),
          newPath: pathOfUriOrPath(newUri),
          overwrite: !!opts.overwrite,
          ignoreIfExists: !!opts.ignoreIfExists,
        },
        [oldUri, newUri]
      )
    );
  }
  entries() {
    return this._edits.slice();
  }
  has(uri) {
    const path = pathOfUriOrPath(uri);
    return (
      this._edits.some((entry) => pathOfUriOrPath(entry.uri) === path) ||
      this._fileOps.some(
        (op) =>
          (op.path !== undefined && op.path === path) ||
          (op.oldPath !== undefined && op.oldPath === path) ||
          (op.newPath !== undefined && op.newPath === path)
      )
    );
  }
  get(uri) {
    const path = pathOfUriOrPath(uri);
    return this._edits
      .filter((entry) => pathOfUriOrPath(entry.uri) === path)
      .map((entry) => {
        const result = {
          newText: entry.text,
          range: new Range(entry.start, entry.end),
        };
        if (entry.newEol !== undefined) result.newEol = entry.newEol;
        return result;
      });
  }
  get size() {
    return this._edits.length + this._fileOps.length;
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
  const length = source.length;
  let start = 0;
  if (source.indexOf('\r') === -1) {
    let lf = source.indexOf('\n');
    while (lf !== -1) {
      lines.push({ text: source.slice(start, lf), start, end: lf, breakEnd: lf + 1 });
      start = lf + 1;
      lf = source.indexOf('\n', start);
    }
    lines.push({ text: source.slice(start), start, end: length, breakEnd: length });
    return lines;
  }
  let lf = source.indexOf('\n');
  let cr = source.indexOf('\r');
  while (lf !== -1 || cr !== -1) {
    if (cr !== -1 && (lf === -1 || cr < lf)) {
      const next = cr + 1 < length && source.startsWith('\n', cr + 1) ? cr + 2 : cr + 1;
      lines.push({ text: source.slice(start, cr), start, end: cr, breakEnd: next });
      start = next;
      cr = source.indexOf('\r', next);
      if (lf !== -1 && lf < next) lf = source.indexOf('\n', next);
    } else {
      const next = lf + 1;
      lines.push({ text: source.slice(start, lf), start, end: lf, breakEnd: next });
      start = next;
      lf = source.indexOf('\n', next);
    }
  }
  lines.push({ text: source.slice(start), start, end: length, breakEnd: length });
  return lines;
}

function computeLineStarts(source) {
  const starts = [0];
  const length = source.length;
  if (length === 0) return starts;
  if (source.indexOf('\r') === -1) {
    let lf = source.indexOf('\n');
    while (lf !== -1) {
      starts.push(lf + 1);
      lf = source.indexOf('\n', lf + 1);
    }
    return starts;
  }
  let lf = source.indexOf('\n');
  let cr = source.indexOf('\r');
  while (lf !== -1 || cr !== -1) {
    if (cr !== -1 && (lf === -1 || cr < lf)) {
      let next = cr + 1;
      if (next < length && source.startsWith('\n', next)) {
        next++;
        lf = source.indexOf('\n', next);
      }
      starts.push(next);
      cr = source.indexOf('\r', next);
    } else {
      const next = lf + 1;
      starts.push(next);
      lf = source.indexOf('\n', next);
    }
  }
  return starts;
}

function lineContentEndFromStarts(source, starts, line) {
  const start = starts[line];
  const next = line + 1 < starts.length ? starts[line + 1] : source.length;
  let end = next;
  if (end > start && source.startsWith('\n', end - 1)) {
    end -= 1;
    if (end > start && source.startsWith('\r', end - 1)) end -= 1;
  } else if (end > start && source.startsWith('\r', end - 1)) {
    end -= 1;
  }
  return end;
}

function positionFromLineStarts(source, starts, offset) {
  const clamped = Math.max(0, Math.min(Math.trunc(Number(offset) || 0), source.length));
  let lo = 0;
  let hi = starts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (starts[mid] <= clamped) lo = mid;
    else hi = mid - 1;
  }
  const start = starts[lo];
  const end = lineContentEndFromStarts(source, starts, lo);
  return new Position(lo, Math.max(0, Math.min(clamped - start, end - start)));
}

function textPositionAtOffset(text, offset) {
  const source = String(text === undefined || text === null ? '' : text);
  return positionFromLineStarts(source, computeLineStarts(source), offset);
}

function textOffsetAtPosition(text, position) {
  const source = String(text === undefined || text === null ? '' : text);
  const starts = computeLineStarts(source);
  const line = Math.max(0, Math.min(Math.trunc(Number(position && position.line) || 0), starts.length - 1));
  const end = lineContentEndFromStarts(source, starts, line);
  const character = Math.max(
    0,
    Math.min(Math.trunc(Number(position && position.character) || 0), end - starts[line])
  );
  return starts[line] + character;
}

function diffTextContentChanges(previousText, nextText) {
  const oldText = String(previousText === undefined || previousText === null ? '' : previousText);
  const newText = String(nextText === undefined || nextText === null ? '' : nextText);
  if (oldText === newText) return [];
  let prefix = 0;
  const maxPrefix = Math.min(oldText.length, newText.length);
  while (prefix < maxPrefix && oldText.charCodeAt(prefix) === newText.charCodeAt(prefix)) prefix++;
  let suffix = 0;
  const maxSuffix = Math.min(oldText.length - prefix, newText.length - prefix);
  while (
    suffix < maxSuffix &&
    oldText.charCodeAt(oldText.length - 1 - suffix) === newText.charCodeAt(newText.length - 1 - suffix)
  ) {
    suffix++;
  }
  const removedStart = prefix;
  const removedEnd = oldText.length - suffix;
  const oldStarts = computeLineStarts(oldText);
  return [
    {
      range: new Range(
        positionFromLineStarts(oldText, oldStarts, removedStart),
        positionFromLineStarts(oldText, oldStarts, removedEnd)
      ),
      rangeOffset: removedStart,
      rangeLength: Math.max(0, removedEnd - removedStart),
      text: newText.slice(prefix, newText.length - suffix),
    },
  ];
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

function looksLikeUriString(value) {
  const text = String(value === undefined || value === null ? '' : value);
  if (!/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(text)) return false;
  // Do not mistake Windows drive paths ("C:\\foo") for a URI scheme.
  if (/^[a-zA-Z]:[\\/]/.test(text)) return false;
  return true;
}

function uriForSnapshotPath(pathValue) {
  const text = String(pathValue === undefined || pathValue === null ? '' : pathValue);
  if (looksLikeUriString(text)) return Uri.parse(text);
  return Uri.file(text);
}

class TextDocument {
  constructor(snapshot, lineStarts) {
    this._text = snapshot.text === undefined || snapshot.text === null ? '' : String(snapshot.text);
    this.uri =
      snapshot.uri && typeof snapshot.uri === 'object' && typeof snapshot.uri.scheme === 'string'
        ? Uri.from(snapshot.uri)
        : uriForSnapshotPath(snapshot.path);
    this.fileName = String(
      snapshot.path === undefined || snapshot.path === null || snapshot.path === ''
        ? this.uri.path || this.uri.toString()
        : snapshot.path
    );
    this.languageId = snapshot.languageId || 'plaintext';
    this.version = typeof snapshot.version === 'number' ? snapshot.version : 1;
    this.isDirty = typeof snapshot.isDirty === 'boolean' ? snapshot.isDirty : false;
    this.isUntitled = this.uri.scheme === 'untitled';
    this.isClosed = typeof snapshot.isClosed === 'boolean' ? snapshot.isClosed : false;
    this._eol = typeof snapshot.eol === 'number' ? snapshot.eol : undefined;
    this.encoding = typeof snapshot.encoding === 'string' && snapshot.encoding ? snapshot.encoding : 'utf8';
    // The host may pass its cached line starts alongside a document snapshot;
    // otherwise they are derived lazily when a line/position API is used.
    this._lineStartsCache = Array.isArray(lineStarts) ? lineStarts : null;
    this._linesCache = null;
  }
  get eol() {
    if (this._eol === undefined) {
      this._eol = this._text.includes('\r\n') ? 2 : 1; // EndOfLine.CRLF when present, otherwise LF.
    }
    return this._eol;
  }
  set eol(value) {
    this._eol = value;
  }
  _lineInfo() {
    if (this._linesCache === null) this._linesCache = computeLines(this._text);
    return this._linesCache;
  }
  _lineStarts() {
    if (this._lineStartsCache === null) {
      this._lineStartsCache = computeLineStarts(this._text);
    }
    return this._lineStartsCache;
  }
  get lineCount() {
    return this._lineStarts().length;
  }
  lineAt(lineOrPosition) {
    const line = typeof lineOrPosition === 'number' ? lineOrPosition : lineOrPosition.line;
    const starts = this._lineStarts();
    if (!Number.isInteger(line) || line < 0 || line >= starts.length) {
      throw new Error(`Illegal value for line: ${line}`);
    }
    const start = starts[line];
    const end = lineContentEndFromStarts(this._text, starts, line);
    const info = {
      text: this._text.slice(start, end),
      start,
      end,
      breakEnd: line + 1 < starts.length ? starts[line + 1] : this._text.length,
    };
    return new TextLine(line, info, line === starts.length - 1);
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
    const starts = this._lineStarts();
    if (p.line >= starts.length) return this._text.length;
    const start = starts[p.line];
    const end = lineContentEndFromStarts(this._text, starts, p.line);
    const character = Math.max(0, Math.min(p.character, end - start));
    return start + character;
  }
  positionAt(offset) {
    const clamped = Math.max(0, Math.min(Math.trunc(offset), this._text.length));
    const starts = this._lineStarts();
    let lo = 0;
    let hi = starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (starts[mid] <= clamped) lo = mid;
      else hi = mid - 1;
    }
    const start = starts[lo];
    const end = lineContentEndFromStarts(this._text, starts, lo);
    return new Position(lo, Math.max(0, Math.min(clamped - start, end - start)));
  }
  validatePosition(position) {
    const p = asPosition(position);
    const starts = this._lineStarts();
    if (p.line >= starts.length) {
      const last = starts.length - 1;
      const start = starts[last];
      const end = lineContentEndFromStarts(this._text, starts, last);
      return new Position(last, end - start);
    }
    const start = starts[p.line];
    const end = lineContentEndFromStarts(this._text, starts, p.line);
    return new Position(p.line, Math.min(p.character, end - start));
  }
  validateRange(range) {
    const r = asRange(range);
    return new Range(this.validatePosition(r.start), this.validatePosition(r.end));
  }
  save() {
    return saveTextDocumentInstance(this);
  }
}

function findOpenTextDocumentForSave(pathOrUri) {
  const path = pathOfUriOrPath(pathOrUri);
  if (!path) return undefined;
  const normalized = nodePath.normalize(path);
  for (const entry of documentCache.values()) {
    if (
      entry &&
      entry.doc &&
      !entry.doc.isClosed &&
      typeof entry.doc.fileName === 'string' &&
      entry.doc.fileName &&
      nodePath.normalize(entry.doc.fileName) === normalized
    ) {
      return entry.doc;
    }
  }
  if (typeof bridge.getDocument === 'function') {
    const snapshot = bridge.getDocument(path);
    if (snapshot) return documentFromSnapshot(snapshot);
  }
  return undefined;
}

async function runWillSaveTextDocument(document, reason) {
  if (!document || onWillSaveTextDocumentEmitter._listeners.length === 0) return true;
  const pending = [];
  const startVersion = document.version;
  const event = {
    document,
    reason: typeof reason === 'number' ? reason : TextDocumentSaveReason.Manual,
    waitUntil(thenable) {
      if (thenable !== undefined && thenable !== null) {
        pending.push(Promise.resolve(thenable));
      }
    },
  };
  onWillSaveTextDocumentEmitter.fire(event);
  if (pending.length === 0) return true;
  const results = await Promise.all(
    pending.map((promise) =>
      promise.catch((err) => {
        try {
          bridge.log(
            `onWillSaveTextDocument participant failed: ${err && err.stack ? err.stack : err}`
          );
        } catch (_err) {
          // ignore logging errors
        }
        return undefined;
      })
    )
  );
  if (document.version !== startVersion) return true;
  const entries = [];
  for (const result of results) {
    if (!Array.isArray(result)) continue;
    for (const edit of result) {
      if (!edit || typeof edit !== 'object' || !edit.range) continue;
      const range = asRange(edit.range);
      entries.push({
        uri: document.uri,
        start: range.start,
        end: range.end,
        text: edit.newText === undefined || edit.newText === null ? '' : String(edit.newText),
      });
    }
  }
  if (entries.length === 0) return true;
  try {
    return await workspace.applyEdit({ entries: () => entries, _fileOps: [] });
  } catch (err) {
    try {
      bridge.log(`onWillSaveTextDocument edit failed: ${err && err.message ? err.message : err}`);
    } catch (_err) {
      // ignore logging errors
    }
    return false;
  }
}

async function saveTextDocumentInstance(document) {
  if (!document || typeof bridge.saveDocument !== 'function') return false;
  await runWillSaveTextDocument(document, TextDocumentSaveReason.Manual);
  const ok = await Promise.resolve(bridge.saveDocument(document.fileName));
  return ok === true;
}


class TaskExecution {
  constructor(task, id) {
    this.task = task;
    this._id = id;
  }
  terminate() {
    if (bridge.taskTerminate) bridge.taskTerminate(this._id);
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

function serializeSelection(selection) {
  if (!selection) return undefined;
  const anchor = selection.anchor !== undefined ? selection.anchor : selection.start;
  const active = selection.active !== undefined ? selection.active : selection.end;
  if (!anchor && !active) return undefined;
  const anchorPos = asPosition(anchor || active);
  const activePos = asPosition(active || anchor);
  return { anchor: serializePosition(anchorPos), active: serializePosition(activePos) };
}

function selectionFromSnapshot(selection) {
  if (!selection) return undefined;
  const anchor = selection.anchor || selection.start || selection;
  const active = selection.active || selection.end || anchor;
  return new Selection(asPosition(anchor), asPosition(active));
}

function documentSnapshotBase(snapshot) {
  if (snapshot && snapshot.uri && typeof snapshot.uri === 'object' && typeof snapshot.uri.scheme === 'string') {
    return Uri.from(snapshot.uri).toString();
  }
  return String(snapshot && snapshot.path !== undefined && snapshot.path !== null ? snapshot.path : '');
}

const documentCache = new Map(); // base -> { languageId, version, text, doc }

function documentSnapshotText(snapshot) {
  return snapshot.text === undefined || snapshot.text === null ? '' : String(snapshot.text);
}

function documentFromSnapshot(snapshot, lineStarts) {
  if (!snapshot) return undefined;
  const hasPath = snapshot.path !== undefined && snapshot.path !== null && snapshot.path !== '';
  const hasUri = snapshot.uri && typeof snapshot.uri === 'object' && typeof snapshot.uri.scheme === 'string';
  if (!hasPath && !hasUri) return undefined;
  const base = documentSnapshotBase(snapshot);
  const languageId = String(snapshot.languageId || '');
  const version = String(snapshot.version || 0);
  const text = documentSnapshotText(snapshot);
  const cached = documentCache.get(base);
  if (
    cached &&
    cached.languageId === languageId &&
    cached.version === version &&
    cached.text === text
  ) {
    if (
      Array.isArray(lineStarts) &&
      cached.doc._lineStartsCache === null
    ) {
      cached.doc._lineStartsCache = lineStarts;
    }
    return cached.doc;
  }
  // Replacing the entry drops the previous cached document for this path.
  const doc = new TextDocument(snapshot, lineStarts);
  documentCache.set(base, { languageId, version, text, doc });
  return doc;
}

class TextEditor {
  constructor(document, snapshot) {
    this.document = document;
    const selection = snapshot ? selectionFromSnapshot(snapshot.selection) : undefined;
    this.selection = selection || new Selection(0, 0, 0, 0);
    this.selections = [this.selection];
    this.options = { tabSize: 4, insertSpaces: true };
    this.viewColumn = 1;
    this.visible = true;
    this._visibleRanges = undefined;
    this._visibleRangesVersion = undefined;
    this._visibleRangesLineCount = undefined;
  }
  get visibleRanges() {
    const doc = this.document;
    if (!doc) return [];
    const lineCount = doc.lineCount;
    if (
      !this._visibleRanges ||
      this._visibleRangesVersion !== doc.version ||
      this._visibleRangesLineCount !== lineCount
    ) {
      const lastLine = Math.max(0, lineCount - 1);
      let lastChar = 0;
      try {
        lastChar = doc.lineAt(lastLine).text.length;
      } catch (_err) {
        lastChar = 0;
      }
      this._visibleRanges = [new Range(0, 0, lastLine, lastChar)];
      this._visibleRangesVersion = doc.version;
      this._visibleRangesLineCount = lineCount;
    }
    return this._visibleRanges;
  }
  _applySnapshotSelection(snapshot) {
    const next = selectionFromSnapshot(snapshot && snapshot.selection);
    if (!next) return false;
    if (this.selection && this.selection.isEqual(next) && this.selection.isReversed === next.isReversed) {
      return false;
    }
    this.selection = next;
    this.selections = [next];
    return true;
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
  insertSnippet(snippet, _options) {
    const snapshot = bridge.getActiveSnapshot ? bridge.getActiveSnapshot() : null;
    const path = this.document ? this.document.fileName : snapshot && snapshot.path;
    if (!path || !bridge.requestSnippet) return Promise.resolve(false);
    let text;
    if (typeof snippet === 'string') {
      text = snippet;
    } else if (snippet && typeof snippet.value === 'string') {
      text = snippet.value;
    } else if (snippet === undefined || snippet === null) {
      text = '';
    } else {
      text = String(snippet);
    }
    const requestId = bridge.nextId();
    return Promise.resolve(bridge.requestSnippet(requestId, path, text)).then((ok) => ok !== false);
  }
}

let cachedActiveBase = null;
let cachedActiveLanguageId = null;
let cachedActiveVersion = null;
let cachedActiveText = null;
let cachedEditor = null;
let lastVisibleRangesBase = null;

function clearActiveEditorCache() {
  cachedActiveBase = null;
  cachedActiveLanguageId = null;
  cachedActiveVersion = null;
  cachedActiveText = null;
  cachedEditor = null;
}

function activeEditor() {
  const snapshot = bridge.getActiveSnapshot ? bridge.getActiveSnapshot() : null;
  if (!snapshot || !snapshot.path) {
    clearActiveEditorCache();
    return undefined;
  }
  const base = documentSnapshotBase(snapshot);
  const languageId = String(snapshot.languageId || '');
  const version = String(snapshot.version || 0);
  const text = documentSnapshotText(snapshot);
  if (
    cachedEditor &&
    cachedActiveBase === base &&
    cachedActiveLanguageId === languageId &&
    cachedActiveVersion === version &&
    cachedActiveText === text
  ) {
    cachedEditor._applySnapshotSelection(snapshot);
    return cachedEditor;
  }
  const doc = documentFromSnapshot(snapshot);
  if (!doc) return undefined;
  cachedActiveBase = base;
  cachedActiveLanguageId = languageId;
  cachedActiveVersion = version;
  cachedActiveText = text;
  cachedEditor = new TextEditor(doc, snapshot);
  return cachedEditor;
}

// ---------------------------------------------------------------------------
// Event emitters (document / configuration / active editor)
// ---------------------------------------------------------------------------

const onDidChangeActiveTextEditorEmitter = new EventEmitter();
const onDidChangeConfigurationEmitter = new EventEmitter();
const onDidChangeWorkspaceFoldersEmitter = new EventEmitter();
const onDidOpenTextDocumentEmitter = new EventEmitter();
const onDidChangeTextDocumentEmitter = new EventEmitter();
const onDidSaveTextDocumentEmitter = new EventEmitter();
const onWillSaveTextDocumentEmitter = new EventEmitter();
const onDidCloseTextDocumentEmitter = new EventEmitter();
const onWillSaveNotebookDocumentEmitter = new EventEmitter();
const onDidChangeWorkspaceTrustedFoldersEmitter = new EventEmitter();
const onDidChangeTextEditorSelectionEmitter = new EventEmitter();
const onDidChangeTextEditorVisibleRangesEmitter = new EventEmitter();
const onDidChangeTextEditorOptionsEmitter = new EventEmitter();
const onDidChangeTextEditorViewColumnEmitter = new EventEmitter();
const onDidChangeVisibleTextEditorsEmitter = new EventEmitter();
const onDidCreateFilesEmitter = new EventEmitter();
const onDidDeleteFilesEmitter = new EventEmitter();
const onDidRenameFilesEmitter = new EventEmitter();
const onWillCreateFilesEmitter = new EventEmitter();
const onWillDeleteFilesEmitter = new EventEmitter();
const onWillRenameFilesEmitter = new EventEmitter();
const onDidWriteTerminalDataEmitter = new EventEmitter();
const onDidExecuteTerminalCommandEmitter = new EventEmitter();
const onDidChangeExtensionsEmitter = new EventEmitter();
const onDidChangeActiveColorThemeEmitter = new EventEmitter();
const onDidChangeWindowStateEmitter = new EventEmitter();
const onDidChangeEnvLogLevelEmitter = new EventEmitter();
const onDidChangeTelemetryEmitter = new EventEmitter();
const onDidChangeShellEmitter = new EventEmitter();
const onDidChangeDiagnosticsEmitter = new EventEmitter();

let activeColorThemeKind = 2; // ColorThemeKind.Dark until the host reports one.
let currentWindowState = { focused: true, active: true };
let envLogLevelValue = 3; // LogLevel.Info

function applyThemeKind(kind) {
  let next = kind;
  if (typeof next === 'string') {
    const normalized = next.toLowerCase();
    if (normalized === 'light') next = 1;
    else if (normalized === 'high-contrast' || normalized === 'highcontrast') next = 3;
    else if (normalized === 'high-contrast-light' || normalized === 'highcontrastlight') next = 4;
    else next = 2;
  }
  next = Number(next);
  if (next !== 1 && next !== 2 && next !== 3 && next !== 4) next = 2;
  if (next === activeColorThemeKind) return;
  activeColorThemeKind = next;
  onDidChangeActiveColorThemeEmitter.fire({ kind: activeColorThemeKind });
}

bridge.dispatch = {
  debugState(activeSession, breakpoints) {
    return loadDebugShim().dispatch.debugState(activeSession, breakpoints);
  },
  debugBreakpoints(breakpoints) {
    return loadDebugShim().dispatch.debugBreakpoints(breakpoints);
  },
  fileSystemWatcherEvent(watcherId, kind, pathValue) {
    fireFileSystemWatcherEvent(watcherId, kind, pathValue);
  },
  webviewViewMessage(viewId, message) {
    fireWebviewViewMessage(viewId, message);
  },
  handleUri(uriString) {
    return fireUriHandler(uriString);
  },
  restoreWebviewPanel(panelId, viewType, title, state) {
    return restoreWebviewPanelApi(panelId, viewType, title, state);
  },
  openCustomEditor(panelId, viewType, path, title) {
    return openCustomEditorApi(panelId, viewType, path, title);
  },
  launchTerminalProfile(id) {
    return launchTerminalProfileImpl(id);
  },
  terminalPtyOpen(id, rows, cols) {
    return openTerminalPty(id, rows, cols);
  },
  terminalPtyInput(id, data) {
    return inputTerminalPty(id, data);
  },
  terminalPtyResize(id, rows, cols) {
    return resizeTerminalPty(id, rows, cols);
  },
  terminalPtyClose(id) {
    return closeTerminalPty(id);
  },
  debugTrackerMessage(sessionId, direction, message) {
    return loadDebugShim().dispatch.debugTrackerMessage(sessionId, direction, message);
  },
  debugTrackerExit(sessionId, code) {
    return loadDebugShim().dispatch.debugTrackerExit(sessionId, code);
  },
  debugCustomEvent(sessionId, event, body) {
    return loadDebugShim().dispatch.debugCustomEvent(sessionId, event, body);
  },
  debugConsoleAppend(sessionId, text, newline) {
    if (typeof bridge.debugConsoleAppend !== 'function') return;
    return loadDebugShim().dispatch.debugConsoleAppend(sessionId, text, newline);
  },
  debugProvideConfigurations(msg) {
    return loadDebugShim().dispatch.debugProvideConfigurations(msg);
  },
  debugResolveConfiguration(msg) {
    return loadDebugShim().dispatch.debugResolveConfiguration(msg);
  },
  debugAdapterDescriptor(msg) {
    return loadDebugShim().dispatch.debugAdapterDescriptor(msg);
  },
  activeEditorChanged(snapshot) {
    const base = snapshot ? documentSnapshotBase(snapshot) : null;
    clearActiveEditorCache();
    const editor = snapshot ? activeEditor() : undefined;
    onDidChangeActiveTextEditorEmitter.fire(editor);
    onDidChangeVisibleTextEditorsEmitter.fire(editor ? [editor] : []);
    if (!base) {
      lastVisibleRangesBase = null;
    } else if (editor && base !== lastVisibleRangesBase) {
      lastVisibleRangesBase = base;
      onDidChangeTextEditorVisibleRangesEmitter.fire({
        textEditor: editor,
        visibleRanges: editor.visibleRanges,
      });
    }
    refreshLanguageStatusItems();
  },
  selectionChanged(snapshot) {
    const editor = activeEditor();
    if (!editor) return;
    if (snapshot) editor._applySnapshotSelection(snapshot);
    onDidChangeTextEditorSelectionEmitter.fire({
      textEditor: editor,
      kind: 1,
      selections: editor.selections,
    });
  },
  configurationChanged(changedKeys) {
    clearConfigurationCaches();
    clearActiveEditorCache();
    const all = !Array.isArray(changedKeys);
    const keys = all
      ? []
      : changedKeys
          .filter((key) => typeof key === 'string' && key)
          .map((key) => String(key));
    onDidChangeConfigurationEmitter.fire({
      affectsConfiguration(requested) {
        if (!requested) return false;
        if (all) return true;
        if (keys.length === 0) return false;
        const target = String(requested);
        for (const key of keys) {
          if (
            key === target ||
            key.startsWith(`${target}.`) ||
            target.startsWith(`${key}.`)
          ) {
            return true;
          }
        }
        return false;
      },
    });
  },
  documentOpened(snapshot, lineStarts) {
    const doc = documentFromSnapshot(snapshot, lineStarts);
    if (doc) onDidOpenTextDocumentEmitter.fire(doc);
  },
  documentChanged(snapshot, lineStarts) {
    if (!snapshot) return;
    const base = documentSnapshotBase(snapshot);
    const previous = documentCache.get(base);
    const previousText = previous ? previous.doc._text : undefined;
    const doc = documentFromSnapshot(snapshot, lineStarts);
    if (!doc) return;
    let contentChanges = [];
    if (Array.isArray(snapshot.contentChanges)) {
      contentChanges = snapshot.contentChanges
        .filter((change) => change && change.range && change.range.start && change.range.end)
        .map((change) => {
          const range = new Range(
            asPosition(change.range.start),
            asPosition(change.range.end)
          );
          const text = change.text === undefined || change.text === null ? '' : String(change.text);
          const result = { range, text };
          if (typeof change.rangeOffset === 'number') result.rangeOffset = change.rangeOffset;
          if (typeof change.rangeLength === 'number') result.rangeLength = change.rangeLength;
          return result;
        });
    } else if (
      previousText !== undefined &&
      previousText !== doc._text &&
      onDidChangeTextDocumentEmitter._listeners.length > 0
    ) {
      contentChanges = diffTextContentChanges(previousText, doc._text);
    }
    onDidChangeTextDocumentEmitter.fire({
      document: doc,
      contentChanges,
      reason: snapshot.reason,
    });
  },
  documentSaved(snapshot) {
    const doc = documentFromSnapshot(snapshot);
    if (doc) onDidSaveTextDocumentEmitter.fire(doc);
  },
  documentClosed(snapshot) {
    if (!snapshot || !snapshot.path) return;
    const base = documentSnapshotBase(snapshot);
    const doc = documentFromSnapshot(snapshot);
    if (cachedActiveBase === base) clearActiveEditorCache();
    if (doc) doc.isClosed = true;
    try {
      if (doc) onDidCloseTextDocumentEmitter.fire(doc);
    } finally {
      documentCache.delete(base);
    }
  },
  progressCancel(requestId) {
    const source = progressSources.get(Number(requestId));
    if (source) {
      try {
        source.cancel();
      } catch (_err) {
        // ignore
      }
    }
  },
  themeChanged(kind) {
    applyThemeKind(kind);
  },
  logLevelChanged(level) {
    const next = Number(level);
    if (Number.isFinite(next) && next !== envLogLevelValue) {
      envLogLevelValue = next;
      onDidChangeEnvLogLevelEmitter.fire(next);
    }
  },
  taskEnded(executionId, exitCode) {
    handleTaskEnded(executionId, exitCode);
  },
  taskInput(executionId, data) {
    const id = String(executionId === undefined || executionId === null ? '' : executionId);
    const executions = isWorkbenchMode() ? bridgeTaskExecutions : activeTaskExecutions;
    const execution =
      taskCustomPtys.get(id) ||
      executions.find((entry) => entry && (entry._id === id || String(entry._id) === id));
    const pty = execution && execution._pty;
    if (pty && typeof pty.handleInput === 'function') {
      try {
        pty.handleInput(String(data === undefined || data === null ? '' : data));
      } catch (err) {
        bridge.log(`custom task input failed: ${err && err.stack ? err.stack : err}`);
      }
    }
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

function normalizeStatusBarAlignment(value) {
  return value === StatusBarAlignment.Right ? StatusBarAlignment.Right : StatusBarAlignment.Left;
}

function normalizeStatusBarPriority(value) {
  if (typeof value !== 'number' || !Number.isFinite(value)) return 0;
  const priority = Math.trunc(value);
  return Math.max(-2147483648, Math.min(2147483647, priority));
}

function statusBarColorString(value) {
  if (typeof value === 'string') return value;
  if (value && typeof value === 'object' && typeof value.id === 'string') return value.id;
  return undefined;
}

function accessibilityInformationPayload(value) {
  if (!value || typeof value !== 'object') return undefined;
  const payload = {
    label: value.label === undefined || value.label === null ? '' : String(value.label),
  };
  if (value.role !== undefined && value.role !== null) {
    payload.role = String(value.role);
  }
  return payload;
}

function createStatusBarItem(alignmentOrId, alignmentOrPriority, priorityArg) {
  let explicitId;
  let alignment = StatusBarAlignment.Left;
  let priority = 0;
  if (typeof alignmentOrId === 'string') {
    explicitId = alignmentOrId;
    alignment = normalizeStatusBarAlignment(alignmentOrPriority);
    priority = normalizeStatusBarPriority(priorityArg);
  } else {
    alignment = normalizeStatusBarAlignment(alignmentOrId);
    priority = normalizeStatusBarPriority(alignmentOrPriority);
  }
  const id =
    explicitId !== undefined && explicitId !== ''
      ? explicitId
      : `statusbar.${++statusBarCounter}`;
  let text = '';
  let tooltip;
  let command;
  let color;
  let backgroundColor;
  let itemName = '';
  let accessibilityInformation;
  let visible = false;
  let disposed = false;

  const payload = (isVisible) => ({
    type: 'statusBar',
    id,
    text: String(text === undefined || text === null ? '' : text),
    tooltip: tooltipToString(tooltip),
    command: commandToString(command),
    visible: isVisible,
    alignment,
    priority,
    color: statusBarColorString(color),
    backgroundColor: statusBarColorString(backgroundColor),
    name: String(itemName === undefined || itemName === null ? '' : itemName),
    accessibilityInformation: accessibilityInformationPayload(accessibilityInformation),
  });

  const emit = () => {
    if (disposed) return;
    bridge.send(payload(visible));
  };

  const item = {
    alignment,
    priority,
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
      itemName = value === undefined || value === null ? '' : String(value);
      emit();
    },
    get accessibilityInformation() {
      return accessibilityInformation;
    },
    set accessibilityInformation(value) {
      accessibilityInformation = value;
      emit();
    },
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
      visible = false;
      const finalPayload = payload(false);
      disposed = true;
      bridge.send(finalPayload);
    },
  };
  return item;
}

function createOutputChannel(name, _options) {
  const channel = String(name === undefined || name === null ? 'Extension Host' : name);
  let disposed = false;
  let logLevel = LogLevel.Info;
  const logLevelEmitter = new EventEmitter();
  const send = (text) => {
    if (!disposed) bridge.send({ type: 'output', channel, text: String(text) });
  };
  const formatMessage = (message, args) => {
    if (args && args.length > 0) return nodeUtil.format(message, ...args);
    return message === undefined || message === null ? '' : String(message);
  };
  const log = (level, message, args) => {
    if (level < logLevel) return;
    send(`${formatMessage(message, args)}\n`);
  };
  return {
    name: channel,
    append(value) {
      send(value);
    },
    appendLine(value) {
      send(`${value === undefined ? '' : String(value)}\n`);
    },
    replace(value) {
      send(value);
    },
    clear() {
      send('');
    },
    show(preserveFocus) {
      if (!disposed) {
        if (typeof bridge.send === 'function') {
          bridge.send({ type: 'outputShow', channel, preserveFocus: !!preserveFocus });
        }
      }
    },
    hide() {},
    dispose() {
      disposed = true;
      logLevelEmitter.dispose();
    },
    trace(message, ...args) {
      log(LogLevel.Trace, message, args);
    },
    debug(message, ...args) {
      log(LogLevel.Debug, message, args);
    },
    info(message, ...args) {
      log(LogLevel.Info, message, args);
    },
    warn(message, ...args) {
      log(LogLevel.Warning, message, args);
    },
    error(message, ...args) {
      log(LogLevel.Error, message, args);
    },
    get logLevel() {
      return logLevel;
    },
    set logLevel(value) {
      const next = Number(value);
      if (!Number.isFinite(next) || next === logLevel) return;
      logLevel = next;
      logLevelEmitter.fire(logLevel);
    },
    onDidChangeLogLevel: logLevelEmitter.event,
  };
}

function noopDisposable() {
  return new Disposable(() => {});
}

function messageLabel(item) {
  if (typeof item === 'string') return item;
  if (item && typeof item === 'object') {
    if (item.title !== undefined && item.title !== null) return String(item.title);
    if (item.label !== undefined && item.label !== null) return String(item.label);
  }
  return String(item);
}

function parseMessageArgs(args) {
  let items = args;
  if (items.length > 0) {
    const first = items[0];
    if (
      first &&
      typeof first === 'object' &&
      !Array.isArray(first) &&
      typeof first.title !== 'string' &&
      ('modal' in first || 'detail' in first)
    ) {
      items = items.slice(1);
    }
  }
  return items;
}

async function showMessageRequest(level, message, args) {
  const items = parseMessageArgs(args);
  const labels = items.map(messageLabel);
  const text = message === undefined || message === null ? '' : String(message);
  if (!bridge.requestMessage) {
    bridge.send({ type: 'message', level, text });
    return undefined;
  }
  const result = await bridge.requestMessage(level, text, labels);
  if (typeof result !== 'string') return undefined;
  const index = labels.indexOf(result);
  if (index < 0) return undefined;
  const item = items[index];
  if (item && typeof item === 'object' && item.isCloseAffordance) return undefined;
  return item;
}

// ---------------------------------------------------------------------------
// Configuration lookup
// ---------------------------------------------------------------------------

const UNSAFE_CONFIG_SEGMENTS = new Set(['__proto__', 'constructor', 'prototype']);

function isUnsafeConfigKey(key) {
  const text = String(key);
  if (!text) return false;
  return text.split('.').some((part) => UNSAFE_CONFIG_SEGMENTS.has(part));
}

function isPlainConfigObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function cloneSafeConfigValue(value, seen) {
  if (value === null || typeof value !== 'object') return value;
  const seenMap = seen || new WeakMap();
  if (seenMap.has(value)) return seenMap.get(value);
  if (Array.isArray(value)) {
    const out = [];
    seenMap.set(value, out);
    for (const item of value) out.push(cloneSafeConfigValue(item, seenMap));
    return out;
  }
  const out = {};
  seenMap.set(value, out);
  for (const [key, child] of Object.entries(value)) {
    if (isUnsafeConfigKey(key)) continue;
    out[key] = cloneSafeConfigValue(child, seenMap);
  }
  return out;
}

function copySafeConfigEntries(target, source) {
  if (!source || typeof source !== 'object' || Array.isArray(source)) return target;
  for (const [key, value] of Object.entries(source)) {
    if (isUnsafeConfigKey(key)) continue;
    if (isPlainConfigObject(value) && isPlainConfigObject(target[key])) {
      target[key] = mergeSafeConfigObjects(target[key], value);
    } else {
      target[key] = cloneSafeConfigValue(value);
    }
  }
  return target;
}

function mergeSafeConfigObjects(base, override) {
  const out = {};
  copySafeConfigEntries(out, base);
  copySafeConfigEntries(out, override);
  return out;
}

function lookupPath(settings, parts) {
  if (parts.length === 0) return { found: true, value: settings };
  if (!settings || typeof settings !== 'object') return { found: false, value: undefined };
  if (parts.some((part) => UNSAFE_CONFIG_SEGMENTS.has(part))) return { found: false, value: undefined };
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
  const key = String(fullKey);
  if (isUnsafeConfigKey(key)) return { found: false, value: undefined };
  if (Object.prototype.hasOwnProperty.call(settings, key)) {
    return { found: true, value: settings[key] };
  }
  return lookupPath(settings, key.split('.'));
}

function languageScopeId(scope) {
  if (!scope) return undefined;
  if (typeof scope === 'string') return scope || undefined;
  if (typeof scope === 'object') {
    if (typeof scope.languageId === 'string' && scope.languageId) return scope.languageId;
    if (scope.document && typeof scope.document.languageId === 'string' && scope.document.languageId) {
      return scope.document.languageId;
    }
  }
  return undefined;
}

let languageSettingsCache = new WeakMap();
let configResolveCache = new WeakMap();
let configDescendantsCache = new WeakMap();
let configChildKeysCache = new WeakMap();
const configProxyCache = new Map();

function clearConfigurationCaches() {
  languageSettingsCache = new WeakMap();
  configResolveCache = new WeakMap();
  configDescendantsCache = new WeakMap();
  configChildKeysCache = new WeakMap();
}

function languageSettingsFor(settings, languageId) {
  if (!languageId || !settings || typeof settings !== 'object') return null;
  let perSettings = languageSettingsCache.get(settings);
  if (perSettings && perSettings.has(languageId)) return perSettings.get(languageId);
  const bracket = `[${languageId}]`;
  const merged = {};
  let found = false;
  const nested = Object.prototype.hasOwnProperty.call(settings, bracket) ? settings[bracket] : undefined;
  if (nested && typeof nested === 'object' && !Array.isArray(nested)) {
    for (const [key, value] of Object.entries(nested)) {
      if (isUnsafeConfigKey(key)) continue;
      merged[key] = value;
      found = true;
    }
  }
  // Also accept flat bracket-prefixed keys written by simple JSONC merges.
  const flatPrefix = `${bracket}.`;
  for (const [key, value] of Object.entries(settings)) {
    if (!key.startsWith(flatPrefix)) continue;
    const inner = key.slice(flatPrefix.length);
    if (!inner || isUnsafeConfigKey(inner)) continue;
    merged[inner] = value;
    found = true;
  }
  const result = found ? merged : null;
  if (!perSettings) {
    perSettings = new Map();
    languageSettingsCache.set(settings, perSettings);
  }
  perSettings.set(languageId, result);
  return result;
}

function configDefaultFor(fullKey) {
  if (typeof bridge.getSettingDefault === 'function') {
    const result = bridge.getSettingDefault(fullKey);
    if (result && typeof result === 'object' && Object.prototype.hasOwnProperty.call(result, 'found')) {
      return result;
    }
    return result !== undefined && result !== null ? { found: true, value: result } : { found: false };
  }
  const defaults = typeof bridge.getSettingDefaults === 'function' ? bridge.getSettingDefaults() : null;
  if (defaults && typeof defaults === 'object' && Object.prototype.hasOwnProperty.call(defaults, fullKey)) {
    return { found: true, value: defaults[fullKey] };
  }
  return { found: false };
}

function languageConfigDefaultFor(languageId, fullKey) {
  if (!languageId) return { found: false };
  if (typeof bridge.getLanguageSettingDefault === 'function') {
    const result = bridge.getLanguageSettingDefault(languageId, fullKey);
    if (result && typeof result === 'object' && Object.prototype.hasOwnProperty.call(result, 'found')) {
      return result;
    }
    return result !== undefined && result !== null ? { found: true, value: result } : { found: false };
  }
  const defaults =
    typeof bridge.getLanguageSettingDefaults === 'function'
      ? bridge.getLanguageSettingDefaults(languageId)
      : null;
  if (defaults && typeof defaults === 'object' && Object.prototype.hasOwnProperty.call(defaults, fullKey)) {
    return { found: true, value: defaults[fullKey] };
  }
  return { found: false };
}

function setNestedConfigValue(target, parts, value) {
  if (!parts.length) return false;
  if (parts.some((part) => !part || UNSAFE_CONFIG_SEGMENTS.has(part))) return false;
  let current = target;
  for (let i = 0; i < parts.length - 1; i++) {
    const part = parts[i];
    if (!isPlainConfigObject(current[part])) {
      current[part] = {};
    }
    current = current[part];
  }
  current[parts[parts.length - 1]] = cloneSafeConfigValue(value);
  return true;
}

function collectConfigSection(settings, prefix) {
  if (!prefix) return { found: true, value: settings };
  const direct = lookupSetting(settings, prefix);
  if (direct.found && !isPlainConfigObject(direct.value)) {
    return { found: true, value: cloneSafeConfigValue(direct.value) };
  }
  const out = {};
  let found = false;
  if (direct.found && isPlainConfigObject(direct.value)) {
    copySafeConfigEntries(out, direct.value);
    found = true;
  }
  const flatPrefix = `${prefix}.`;
  for (const [key, value] of Object.entries(settings || {})) {
    if (!key.startsWith(flatPrefix)) continue;
    if (setNestedConfigValue(out, key.slice(flatPrefix.length).split('.'), value)) {
      found = true;
    }
  }
  return found ? { found: true, value: out } : { found: false };
}

function collectDefaultSection(prefix, languageId) {
  const out = {};
  const apply = (source, languageScoped) => {
    if (!source || typeof source !== 'object') return;
    for (const [key, value] of Object.entries(source)) {
      if (languageScoped && typeof bridge.getLanguageSettingDefault === 'function') {
        const allowed = bridge.getLanguageSettingDefault(languageId, key);
        if (!allowed || !allowed.found) continue;
      }
      if (!prefix) {
        if (isUnsafeConfigKey(key)) continue;
        out[key] = cloneSafeConfigValue(value);
        continue;
      }
      if (key === prefix) {
        if (isPlainConfigObject(value)) copySafeConfigEntries(out, value);
        continue;
      }
      if (!key.startsWith(`${prefix}.`)) continue;
      setNestedConfigValue(out, key.slice(prefix.length + 1).split('.'), value);
    }
  };
  apply(typeof bridge.getSettingDefaults === 'function' ? bridge.getSettingDefaults() : {}, false);
  if (languageId) {
    const langDefaults =
      typeof bridge.getLanguageSettingDefaults === 'function'
        ? bridge.getLanguageSettingDefaults(languageId)
        : {};
    apply(langDefaults, true);
  }
  return out;
}

function schemaDefaultFromSchema(schema, depth) {
  if (!isPlainConfigObject(schema) || depth > 4) return { found: false };
  if (Object.prototype.hasOwnProperty.call(schema, 'default') && schema.default !== undefined) {
    return { found: true, value: cloneSafeConfigValue(schema.default) };
  }
  if (Array.isArray(schema.enum) && schema.enum.length > 0) {
    return { found: true, value: cloneSafeConfigValue(schema.enum[0]) };
  }
  const rawTypes = Array.isArray(schema.type)
    ? schema.type
    : schema.type !== undefined
      ? [schema.type]
      : [];
  const type = rawTypes.find((item) => typeof item === 'string');
  if (type === 'array') return { found: true, value: [] };
  if (type === 'boolean') return { found: true, value: false };
  if (type === 'integer' || type === 'number') {
    const minimum =
      typeof schema.minimum === 'number' && Number.isFinite(schema.minimum) ? schema.minimum : 0;
    return { found: true, value: minimum };
  }
  if (type === 'string') return { found: true, value: '' };
  if (type === 'null') return { found: true, value: null };
  if (type === 'object' || isPlainConfigObject(schema.properties)) {
    const out = {};
    if (isPlainConfigObject(schema.properties)) {
      for (const [key, subSchema] of Object.entries(schema.properties)) {
        if (isUnsafeConfigKey(key)) continue;
        const child = schemaDefaultFromSchema(subSchema, depth + 1);
        if (child.found) out[key] = child.value;
      }
    }
    return { found: true, value: out };
  }
  return { found: false };
}

function schemaConfigDefaultFor(fullKey) {
  if (!fullKey || isUnsafeConfigKey(fullKey)) return { found: false };
  const schema = typeof bridge.getSettingSchema === 'function' ? bridge.getSettingSchema(fullKey) : null;
  return schemaDefaultFromSchema(schema, 0);
}

function hasConfigDescendants(prefix, languageId) {
  if (!prefix) return true;
  if (isUnsafeConfigKey(prefix)) return false;
  const settings = (bridge.getSettings ? bridge.getSettings() : {}) || {};
  let perSettings = configDescendantsCache.get(settings);
  const cacheKey = `${languageId || ''}\u0000${prefix}`;
  if (perSettings && perSettings.has(cacheKey)) return perSettings.get(cacheKey);
  const prefixDot = `${prefix}.`;
  let found = false;
  const inspectMap = (map) => {
    if (found || !map || typeof map !== 'object') return;
    for (const key of Object.keys(map)) {
      if (key.startsWith(prefixDot)) {
        found = true;
        return;
      }
    }
    if (Object.prototype.hasOwnProperty.call(map, prefix) && isPlainConfigObject(map[prefix])) {
      found = true;
      return;
    }
    const nested = lookupSetting(map, prefix);
    if (nested.found && isPlainConfigObject(nested.value)) found = true;
  };
  inspectMap(typeof bridge.getSettingDefaults === 'function' ? bridge.getSettingDefaults() : null);
  inspectMap(settings);
  if (!found && languageId) {
    if (typeof bridge.getLanguageSettingDefaults === 'function') {
      inspectMap(bridge.getLanguageSettingDefaults(languageId));
    }
    inspectMap(languageSettingsFor(settings, languageId));
  }
  if (!perSettings) {
    perSettings = new Map();
    configDescendantsCache.set(settings, perSettings);
  }
  perSettings.set(cacheKey, found);
  return found;
}

function collectConfigChildKeys(prefix, languageId) {
  const settings = (bridge.getSettings ? bridge.getSettings() : {}) || {};
  let perSettings = configChildKeysCache.get(settings);
  const cacheKey = `${languageId || ''}\u0000${prefix}`;
  if (perSettings && perSettings.has(cacheKey)) return new Set(perSettings.get(cacheKey));
  const keys = new Set();
  const addKey = (key, map) => {
    if (typeof key !== 'string' || !key || isUnsafeConfigKey(key)) return;
    if (!prefix) {
      const head = key.split('.')[0];
      if (head && !head.startsWith('[') && !UNSAFE_CONFIG_SEGMENTS.has(head)) keys.add(head);
      return;
    }
    if (key === prefix) {
      if (map && isPlainConfigObject(map[key])) {
        for (const child of Object.keys(map[key])) {
          if (!isUnsafeConfigKey(child)) keys.add(child);
        }
      }
      return;
    }
    if (!key.startsWith(`${prefix}.`)) return;
    const rest = key.slice(prefix.length + 1);
    if (!rest) return;
    const head = rest.split('.')[0];
    if (head && !UNSAFE_CONFIG_SEGMENTS.has(head)) keys.add(head);
  };
  const visit = (map) => {
    if (!map || typeof map !== 'object') return;
    for (const key of Object.keys(map)) addKey(key, map);
    if (prefix) {
      const nested = lookupSetting(map, prefix);
      if (nested.found && isPlainConfigObject(nested.value)) {
        for (const child of Object.keys(nested.value)) {
          if (!isUnsafeConfigKey(child)) keys.add(child);
        }
      }
    }
  };
  visit(typeof bridge.getSettingDefaults === 'function' ? bridge.getSettingDefaults() : null);
  visit(settings);
  if (languageId) {
    if (typeof bridge.getLanguageSettingDefaults === 'function') {
      const langDefaults = bridge.getLanguageSettingDefaults(languageId);
      if (langDefaults && typeof langDefaults === 'object') {
        for (const key of Object.keys(langDefaults)) {
          if (typeof bridge.getLanguageSettingDefault === 'function') {
            const allowed = bridge.getLanguageSettingDefault(languageId, key);
            if (!allowed || !allowed.found) continue;
          }
          addKey(key, langDefaults);
        }
      }
    }
    const langSettings = languageSettingsFor(settings, languageId);
    if (langSettings) {
      for (const key of Object.keys(langSettings)) addKey(key, langSettings);
    }
  }
  const keysArray = Array.from(keys);
  if (!perSettings) {
    perSettings = new Map();
    configChildKeysCache.set(settings, perSettings);
  }
  perSettings.set(cacheKey, keysArray);
  return keys;
}

function buildSectionSnapshot(prefix, languageId) {
  const settings = (bridge.getSettings ? bridge.getSettings() : {}) || {};
  const defaults = collectDefaultSection(prefix || '', languageId);
  if (!prefix) return mergeSafeConfigObjects(defaults, settings);
  let out = defaults;
  const explicit = collectConfigSection(settings, prefix);
  if (explicit.found && isPlainConfigObject(explicit.value)) {
    out = mergeSafeConfigObjects(out, explicit.value);
  }
  if (languageId) {
    const langSettings = languageSettingsFor(settings, languageId);
    if (langSettings) {
      const langExplicit = collectConfigSection(langSettings, prefix);
      if (langExplicit.found && isPlainConfigObject(langExplicit.value)) {
        out = mergeSafeConfigObjects(out, langExplicit.value);
      }
    }
  }
  return out;
}

function resolveConfigurationValue(fullKey, languageId) {
  const settings = (bridge.getSettings ? bridge.getSettings() : {}) || {};
  let perSettings = configResolveCache.get(settings);
  const cacheKey = `${languageId || ''}\u0000${fullKey}`;
  if (perSettings && perSettings.has(cacheKey)) return perSettings.get(cacheKey);
  let result;
  if (languageId) {
    const languageSettings = languageSettingsFor(settings, languageId);
    if (languageSettings) {
      const override = lookupSetting(languageSettings, fullKey);
      if (override.found) result = override;
    }
  }
  if (!result) {
    const explicit = lookupSetting(settings, fullKey);
    if (explicit.found) result = explicit;
  }
  if (!result && languageId) {
    const languageDefault = languageConfigDefaultFor(languageId, fullKey);
    if (languageDefault.found) result = languageDefault;
  }
  if (!result) result = configDefaultFor(fullKey);
  if (!perSettings) {
    perSettings = new Map();
    configResolveCache.set(settings, perSettings);
  }
  perSettings.set(cacheKey, result);
  return result;
}

function configPropertyResult(prefix, prop, languageId, proxyCache) {
  const text = String(prop);
  if (!text || isUnsafeConfigKey(text) || text === 'then' || text === 'toJSON') {
    return { found: false };
  }
  const full = prefix ? `${prefix}.${text}` : text;
  const resolved = resolveConfigurationValue(full, languageId);
  if (resolved.found) return { found: true, value: cloneSafeConfigValue(resolved.value) };
  if (hasConfigDescendants(full, languageId)) {
    return { found: true, value: createConfigProxy(full, languageId, false, proxyCache) };
  }
  const schemaDefault = schemaConfigDefaultFor(full);
  if (schemaDefault.found) return schemaDefault;
  return { found: false };
}

function configPropertyExists(prefix, prop, languageId) {
  const text = String(prop);
  if (!text || isUnsafeConfigKey(text) || text === 'then' || text === 'toJSON') return false;
  const full = prefix ? `${prefix}.${text}` : text;
  if (resolveConfigurationValue(full, languageId).found) return true;
  if (hasConfigDescendants(full, languageId)) return true;
  return schemaConfigDefaultFor(full).found;
}

function createConfigProxy(prefix, languageId, includeMethods, proxyCache) {
  const cacheKey = `${includeMethods ? 'm' : 'v'}:${languageId || ''}\u0000${prefix}`;
  if (proxyCache && proxyCache.has(cacheKey)) return proxyCache.get(cacheKey);
  const target = {};
  const fullKey = (key) => (prefix ? `${prefix}.${key}` : String(key));
  const settingsNow = () => (bridge.getSettings ? bridge.getSettings() : {}) || {};
  if (includeMethods) {
    const methods = {
      get(key, defaultValue) {
        if (key === undefined || key === null || key === '') {
          if (!prefix) {
            const settings = settingsNow();
            const defaults = collectDefaultSection('', languageId);
            const merged = mergeSafeConfigObjects(defaults, settings);
            return Object.keys(merged).length > 0 || defaultValue === undefined ? merged : defaultValue;
          }
          const settings = settingsNow();
          const explicit = collectConfigSection(settings, prefix);
          if (explicit.found && explicit.value !== undefined && !isPlainConfigObject(explicit.value)) {
            return cloneSafeConfigValue(explicit.value);
          }
          const snapshot = buildSectionSnapshot(prefix, languageId);
          if (Object.keys(snapshot).length > 0) return snapshot;
          if (explicit.found && explicit.value !== undefined) {
            return cloneSafeConfigValue(explicit.value);
          }
          return defaultValue;
        }
        const full = fullKey(key);
        const result = resolveConfigurationValue(full, languageId);
        if (result.found) return cloneSafeConfigValue(result.value);
        if (hasConfigDescendants(full, languageId)) {
          return createConfigProxy(full, languageId, false, proxyCache);
        }
        const schemaDefault = schemaConfigDefaultFor(full);
        if (schemaDefault.found) return schemaDefault.value;
        return defaultValue;
      },
      has(key) {
        return resolveConfigurationValue(fullKey(key), languageId).found;
      },
      inspect(key) {
        const full = fullKey(key);
        const settings = settingsNow();
        const explicit = lookupSetting(settings, full);
        const languageOverride = languageId
          ? lookupSetting(languageSettingsFor(settings, languageId) || {}, full)
          : { found: false };
        const languageDefault = languageId
          ? languageConfigDefaultFor(languageId, full)
          : { found: false };
        const defaultValue = configDefaultFor(full);
        const result = {
          key: full,
          defaultValue: defaultValue.found ? cloneSafeConfigValue(defaultValue.value) : undefined,
          defaultLanguageValue: languageDefault.found
            ? cloneSafeConfigValue(languageDefault.value)
            : undefined,
          globalValue: explicit.found ? cloneSafeConfigValue(explicit.value) : undefined,
          workspaceValue: explicit.found ? cloneSafeConfigValue(explicit.value) : undefined,
          workspaceFolderValue: undefined,
          globalLanguageValue: languageOverride.found
            ? cloneSafeConfigValue(languageOverride.value)
            : undefined,
          workspaceLanguageValue: undefined,
          workspaceFolderLanguageValue: undefined,
        };
        if (languageId) result.languageIds = [languageId];
        return result;
      },
      update(key, value, configurationTarget, overrideInLanguage) {
        let updateKey = fullKey(key);
        if (overrideInLanguage && languageId) {
          updateKey = `[${languageId}].${updateKey}`;
        }
        let target = configurationTarget;
        if (target === true) target = 1;
        else if (target === false || target === undefined || target === null) target = 2;
        else if (target !== 1 && target !== 2 && target !== 3) target = 2;
        if (typeof bridge.updateSetting === 'function') {
          return Promise.resolve(bridge.updateSetting(updateKey, value, target)).then(() => undefined);
        }
        if (typeof bridge.send === 'function') {
          bridge.send({
            type: 'settingUpdate',
            key: updateKey,
            value: value === undefined ? null : value,
            target,
          });
        }
        return Promise.resolve();
      },
    };
    for (const name of Object.keys(methods)) {
      Object.defineProperty(target, name, {
        value: methods[name],
        enumerable: false,
        configurable: true,
        writable: false,
      });
    }
  }
  const proxy = new Proxy(target, {
    get(obj, prop) {
      if (typeof prop === 'symbol') return Reflect.get(obj, prop, obj);
      if (Object.prototype.hasOwnProperty.call(obj, prop)) return Reflect.get(obj, prop, obj);
      const text = String(prop);
      if (UNSAFE_CONFIG_SEGMENTS.has(text)) return Reflect.get(obj, prop, obj);
      if (text === 'then' || text === 'toJSON') return undefined;
      if (text in Object.prototype) return Reflect.get(obj, prop, obj);
      const result = configPropertyResult(prefix, prop, languageId, proxyCache);
      return result.found ? result.value : undefined;
    },
    has(obj, prop) {
      if (typeof prop === 'symbol') return Reflect.has(obj, prop);
      if (Object.prototype.hasOwnProperty.call(obj, prop)) return true;
      const text = String(prop);
      if (UNSAFE_CONFIG_SEGMENTS.has(text)) return Reflect.has(obj, prop);
      if (text === 'then' || text === 'toJSON') return false;
      if (text in Object.prototype) return true;
      return configPropertyExists(prefix, prop, languageId);
    },
    ownKeys(obj) {
      const keys = new Set(Reflect.ownKeys(obj));
      for (const key of collectConfigChildKeys(prefix, languageId)) keys.add(key);
      return Array.from(keys);
    },
    getOwnPropertyDescriptor(obj, prop) {
      const own = Reflect.getOwnPropertyDescriptor(obj, prop);
      if (own) return own;
      if (typeof prop === 'symbol') return undefined;
      const text = String(prop);
      if (
        isUnsafeConfigKey(text) ||
        text === 'then' ||
        text === 'toJSON' ||
        text in Object.prototype
      ) {
        return undefined;
      }
      if (!configPropertyExists(prefix, prop, languageId)) return undefined;
      const result = configPropertyResult(prefix, prop, languageId, proxyCache);
      if (!result.found) return undefined;
      return {
        value: result.value,
        writable: false,
        enumerable: true,
        configurable: true,
      };
    },
    set() {
      return true;
    },
    deleteProperty() {
      return true;
    },
  });
  if (proxyCache) proxyCache.set(cacheKey, proxy);
  return proxy;
}

function getConfiguration(section, scope) {
  const prefix = section === undefined || section === null ? '' : String(section);
  const languageId = languageScopeId(scope);
  return createConfigProxy(prefix, languageId, true, configProxyCache);
}

function asUriOrParse(value) {
  if (value instanceof Uri) return value;
  if (typeof value === 'string') return Uri.parse(value);
  return Uri.file(String(value === undefined || value === null ? '' : value));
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

const languageIdPathCache = new Map();

function languageIdForPath(path) {
  const key = String(path || '');
  if (languageIdPathCache.has(key)) return languageIdPathCache.get(key);
  let result;
  if (typeof bridge.languageIdForPath === 'function') {
    const contributed = bridge.languageIdForPath(path);
    if (typeof contributed === 'string' && contributed) result = contributed;
  }
  if (!result) {
    const ext = nodePath.extname(key).slice(1).toLowerCase();
    result = LANGUAGE_BY_EXT[ext] || 'plaintext';
  }
  if (languageIdPathCache.size >= 2048) languageIdPathCache.clear();
  languageIdPathCache.set(key, result);
  return result;
}

function normalizeGlob(pattern) {
  return String(pattern || '').replace(/\\/g, '/').replace(/^\.?\//, '');
}

function selectorPatternMatches(pattern, document) {
  if (pattern === undefined || pattern === null) return true;
  const fileName = String(document.fileName || '').replace(/\\/g, '/');
  if (typeof pattern === 'string') {
    const re = globToRegExp(pattern);
    return re.test(fileName) || re.test(nodePath.basename(fileName));
  }
  if (typeof pattern === 'object') {
    const rawBase = pattern.base || pattern.baseUri;
    const base = pathOfUriOrPath(rawBase);
    const pat = pattern.pattern === undefined ? '**/*' : String(pattern.pattern);
    const re = globToRegExp(pat);
    if (base) {
      const normalizedBase = normalizeGlob(base).replace(/\/+$/, '');
      if (fileName === normalizedBase) return re.test('');
      if (!fileName.startsWith(`${normalizedBase}/`)) return false;
      const rel = fileName.slice(normalizedBase.length + 1);
      return re.test(rel);
    }
    return re.test(fileName);
  }
  return false;
}

function selectorScore(selector, document) {
  if (!selector || !document) return 0;
  if (Array.isArray(selector)) {
    let best = 0;
    for (const item of selector) {
      const value = selectorScore(item, document);
      if (value === 10) return 10;
      if (value > best) best = value;
    }
    return best;
  }
  if (typeof selector === 'string') {
    if (selector === '*') return 5;
    return selector === document.languageId ? 10 : 0;
  }
  if (typeof selector !== 'object') return 0;
  if (selector.not && selectorScore(selector.not, document) > 0) return 0;
  const scheme = document.uri && document.uri.scheme;
  let ret = 0;
  if (selector.scheme) {
    if (selector.scheme === scheme) ret = 10;
    else if (selector.scheme === '*') ret = 5;
    else return 0;
  }
  if (selector.language) {
    if (selector.language === document.languageId) ret = 10;
    else if (selector.language === '*') ret = Math.max(ret, 5);
    else return 0;
  }
  if (selector.pattern) {
    if (selectorPatternMatches(selector.pattern, document)) ret = 10;
    else return 0;
  }
  return ret;
}

function selectorMatches(selector, document) {
  return selectorScore(selector, document) > 0;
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
// Localization and language status
// ---------------------------------------------------------------------------

function l10nFormat(message, args) {
  let text = message === undefined || message === null ? '' : String(message);
  if (Array.isArray(args)) {
    return text.replace(/\{(\d+)\}/g, (match, index) => {
      const n = Number(index);
      return Number.isInteger(n) && n >= 0 && n < args.length ? String(args[n]) : match;
    });
  }
  if (args && typeof args === 'object') {
    return text.replace(/\{([^{}]+)\}/g, (match, key) =>
      Object.prototype.hasOwnProperty.call(args, key) ? String(args[key]) : match
    );
  }
  return text;
}

const l10n = {
  t(messageOrOptions, ...rest) {
    let message;
    let args;
    if (messageOrOptions && typeof messageOrOptions === 'object') {
      message = messageOrOptions.message;
      args = messageOrOptions.args;
    } else {
      message = messageOrOptions;
      args =
        rest.length === 1 && rest[0] && typeof rest[0] === 'object' && !Array.isArray(rest[0])
          ? rest[0]
          : rest;
    }
    return l10nFormat(message, args);
  },
  bundle: undefined,
  uri: undefined,
};

let languageStatusCounter = 0;
const languageStatusItems = new Set();

function languageStatusDocument() {
  const snapshot = bridge.getActiveSnapshot ? bridge.getActiveSnapshot() : null;
  if (!snapshot || !snapshot.path) return null;
  const fileName = String(snapshot.path);
  const scheme = fileName.startsWith('untitled:') ? 'untitled' : 'file';
  return {
    fileName,
    languageId: String(snapshot.languageId || 'plaintext'),
    uri: { scheme },
  };
}

function refreshLanguageStatusItems() {
  for (const entry of languageStatusItems) {
    try {
      entry.emit();
    } catch (_err) {
      // A failing extension item must not break active-editor updates.
    }
  }
}

function createLanguageStatusItem(id, selector) {
  const bridgeId = `langstatus.${++languageStatusCounter}`;
  let name = id === undefined || id === null ? '' : String(id);
  let severity = 0;
  let text = '';
  let detail;
  let busy = false;
  let command;
  let accessibilityInformation;
  let visible = true;
  let disposed = false;

  const selectorVisible = () => {
    const document = languageStatusDocument();
    if (!document) return false;
    if (selector === undefined || selector === null) return true;
    return selectorMatches(selector, document);
  };

  const emit = () => {
    if (disposed) return;
    bridge.send({
      type: 'statusBar',
      id: bridgeId,
      text: String(text || name || ''),
      tooltip: tooltipToString(detail || name || ''),
      command: commandToString(command),
      visible: visible && selectorVisible(),
      alignment: StatusBarAlignment.Right,
      priority: 0,
      severity: severity === 1 || severity === 2 ? severity : 0,
      busy,
      name: String(name === undefined || name === null ? '' : name),
      accessibilityInformation: accessibilityInformationPayload(accessibilityInformation),
    });
  };

  const item = {
    id: id === undefined || id === null ? '' : String(id),
    selector,
    get name() {
      return name;
    },
    set name(v) {
      name = v === undefined || v === null ? '' : String(v);
      emit();
    },
    get severity() {
      return severity;
    },
    set severity(v) {
      severity = typeof v === 'number' ? v : 0;
      emit();
    },
    get text() {
      return text;
    },
    set text(v) {
      text = v === undefined || v === null ? '' : String(v);
      emit();
    },
    get detail() {
      return detail;
    },
    set detail(v) {
      detail = v === undefined || v === null ? undefined : String(v);
      emit();
    },
    get busy() {
      return busy;
    },
    set busy(v) {
      busy = !!v;
      emit();
    },
    get command() {
      return command;
    },
    set command(v) {
      command = v;
      emit();
    },
    get accessibilityInformation() {
      return accessibilityInformation;
    },
    set accessibilityInformation(v) {
      accessibilityInformation = v;
      emit();
    },
    show() {
      if (disposed || visible) return;
      visible = true;
      emit();
    },
    hide() {
      if (disposed || !visible) return;
      visible = false;
      emit();
    },
    dispose() {
      if (disposed) return;
      visible = false;
      emit();
      disposed = true;
      languageStatusItems.delete(entry);
    },
  };
  const entry = { emit };
  languageStatusItems.add(entry);
  emit();
  return item;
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
      let viewType;
      let options;
      if (id === 'vscode.openWith') {
        options = args[2] && typeof args[2] === 'object' ? args[2] : {};
        if (typeof args[1] === 'string' && args[1].trim()) viewType = args[1].trim();
      } else if (id === 'vscode.openWith.default') {
        options = args[1] && typeof args[1] === 'object' ? args[1] : {};
        viewType = 'default';
      } else {
        options = args[1] && typeof args[1] === 'object' ? args[1] : {};
      }
      if (target && bridge.showDocument) {
        const showOptions = viewType ? Object.assign({}, options, { viewType }) : options;
        return Promise.resolve(bridge.showDocument(target, showOptions)).then(() => undefined);
      }
      return Promise.resolve();
    }
    if (id === 'vscode.diff' || id === 'vscode.changes') {
      const target = pathArg(args[0]) || pathArg(args[1]);
      if (target && bridge.showDocument) {
        return Promise.resolve(bridge.showDocument(target)).then(() => undefined);
      }
      return Promise.resolve();
    }
    if (id === 'setContext') {
      const key = args[0];
      const value = args[1];
      if (typeof key === 'string' && key) {
        if (typeof bridge.setContext === 'function') {
          bridge.setContext(key, value);
        } else if (typeof bridge.send === 'function') {
          bridge.send({ type: 'contextKey', key, value });
        }
      }
      return Promise.resolve(undefined);
    }
    if (id === 'editor.action.insertSnippet') {
      const arg = args[0];
      let text;
      if (typeof arg === 'string') {
        text = arg;
      } else if (arg && typeof arg === 'object') {
        const snippet = arg.snippet;
        if (typeof snippet === 'string') text = snippet;
        else if (snippet && typeof snippet.value === 'string') text = snippet.value;
      }
      const editor = activeEditor();
      if (editor && text !== undefined) return editor.insertSnippet(text);
    }
    if (
      id === 'workbench.action.chat.open' ||
      id === 'vscode.editorChat.start' ||
      id === 'inlineChat.start' ||
      id === 'interactiveEditor.start'
    ) {
      return Promise.resolve().then(() => bridge.executeCommand(id, args));
    }
    if (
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
  registerDiffInformationCommand(command, callback, thisArg) {
    if (typeof command !== 'string') throw new Error('command must be a string');
    if (typeof callback !== 'function') throw new Error('command callback must be a function');
    return commands.registerCommand(command, (...args) => {
      const diffInformation = Array.isArray(args[0]) ? args[0] : [];
      const rest = Array.isArray(args[0]) ? args.slice(1) : args;
      return callback.apply(thisArg, [diffInformation, ...rest]);
    });
  },
};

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

function registerTreeDataProvider(viewId, provider) {
  if (!provider || typeof provider !== 'object') {
    throw new Error('registerTreeDataProvider requires a provider object');
  }
  const token = {};
  const id = String(viewId);
  bridge.registerTreeDataProvider(id, provider, token);
  return new Disposable(() => bridge.unregisterTreeDataProvider(id, token));
}

function createTreeView(viewId, options) {
  const provider = options && options.treeDataProvider ? options.treeDataProvider : options;
  if (!provider || typeof provider !== 'object') {
    throw new Error('createTreeView requires a treeDataProvider');
  }
  const token = {};
  const id = String(viewId);
  bridge.registerTreeDataProvider(id, provider, token);
  const selectionEmitter = new EventEmitter();
  const expandEmitter = new EventEmitter();
  const collapseEmitter = new EventEmitter();
  const visibilityEmitter = new EventEmitter();
  const checkboxEmitter = new EventEmitter();
  return {
    get visible() {
      return true;
    },
    get selection() {
      return [];
    },
    set selection(_value) {},
    onDidChangeSelection: selectionEmitter.event,
    onDidExpandElement: expandEmitter.event,
    onDidCollapseElement: collapseEmitter.event,
    onDidChangeVisibility: visibilityEmitter.event,
    onDidChangeCheckboxState: checkboxEmitter.event,
    reveal(_element, _options) {
      return Promise.resolve();
    },
    dispose() {
      selectionEmitter.dispose();
      expandEmitter.dispose();
      collapseEmitter.dispose();
      visibilityEmitter.dispose();
      checkboxEmitter.dispose();
      bridge.unregisterTreeDataProvider(id, token);
    },
  };
}

function createWebviewPanelApi(viewType, title, showOptions, options) {
  const panelId = String(bridge.createWebviewPanel(String(viewType), String(title), showOptions || {}));
  return buildWebviewPanel(panelId, viewType, title, showOptions, options);
}

function buildWebviewPanel(panelId, viewType, title, showOptions, options) {
  panelId = String(panelId);
  const receiveEmitter = new EventEmitter();
  const disposeEmitter = new EventEmitter();
  const viewStateEmitter = new EventEmitter();
  let html = '';
  let disposed = false;
  const webview = {
    options: options || {},
    cspSource: 'bucode-webview:',
    get html() {
      return html;
    },
    set html(value) {
      html = value === undefined || value === null ? '' : String(value);
      if (!disposed) bridge.updateWebview(panelId, html);
    },
    postMessage(message) {
      if (disposed) return Promise.resolve(false);
      return Promise.resolve(bridge.postWebviewMessage(panelId, message));
    },
    asWebviewUri(uri) {
      return uri;
    },
    onDidReceiveMessage: receiveEmitter.event,
  };
  const panel = {
    viewType: String(viewType),
    title: String(title),
    viewColumn:
      showOptions && typeof showOptions.viewColumn === 'number' ? showOptions.viewColumn : ViewColumn.One,
    active: true,
    visible: true,
    webview,
    onDidDispose: disposeEmitter.event,
    onDidChangeViewState: viewStateEmitter.event,
    reveal() {
      if (!disposed) bridge.revealWebview(panelId);
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      try {
        disposeEmitter.fire();
      } catch (_err) {
        // ignore listener failures during disposal
      }
      bridge.disposeWebview(panelId);
    },
  };
  bridge.registerWebviewPanel(panelId, {
    fireMessage(message) {
      try {
        receiveEmitter.fire(message);
      } catch (err) {
        bridge.log(`webview message listener failed: ${err && err.stack ? err.stack : err}`);
      }
    },
    fireDispose() {
      if (disposed) return;
      disposed = true;
      try {
        disposeEmitter.fire();
      } catch (_err) {
        // ignore
      }
    },
  });
  disposeEmitter.event(() => {
    receiveEmitter.dispose();
    viewStateEmitter.dispose();
  });
  return panel;
}

const webviewPanelSerializers = new Map();

function registerWebviewPanelSerializer(viewType, serializer) {
  if (!serializer || typeof serializer !== 'object') {
    throw new Error('registerWebviewPanelSerializer requires a serializer object');
  }
  const id = String(viewType);
  const token = {};
  webviewPanelSerializers.set(id, { serializer, token });
  if (typeof bridge.registerWebviewPanelSerializer === 'function') {
    bridge.registerWebviewPanelSerializer(id, token);
  }
  return new Disposable(() => {
    const entry = webviewPanelSerializers.get(id);
    if (entry && entry.token === token) webviewPanelSerializers.delete(id);
    if (typeof bridge.unregisterWebviewPanelSerializer === 'function') {
      bridge.unregisterWebviewPanelSerializer(id, token);
    }
  });
}

async function restoreWebviewPanelApi(panelId, viewType, title, state) {
  const id = String(viewType);
  const entry = webviewPanelSerializers.get(id);
  if (!entry || !entry.serializer || typeof entry.serializer.deserializeWebviewPanel !== 'function') {
    return false;
  }
  const panel = buildWebviewPanel(
    String(panelId),
    id,
    title === undefined || title === null ? '' : String(title),
    { viewColumn: ViewColumn.One },
    {}
  );
  try {
    await entry.serializer.deserializeWebviewPanel(panel, state);
    return true;
  } catch (err) {
    try {
      bridge.log(`webview panel serializer '${id}' failed: ${err && err.stack ? err.stack : err}`);
    } catch (_err) {
      // ignore
    }
    try {
      panel.dispose();
    } catch (_err) {
      // ignore
    }
    return false;
  }
}

const customEditorProviders = new Map(); // viewType -> { provider, options, token }
const customEditorDocuments = new Map(); // `${viewType}\0${path}` -> { document, refs }

function registerCustomEditorProviderImpl(viewType, provider, options) {
  const id = String(viewType === undefined || viewType === null ? '' : viewType);
  if (!id) throw new Error('registerCustomEditorProvider requires a viewType');
  if (!provider || typeof provider !== 'object') {
    throw new Error('registerCustomEditorProvider requires a provider object');
  }
  const isText = typeof provider.resolveCustomTextEditor === 'function';
  const isCustom =
    typeof provider.openCustomDocument === 'function' &&
    typeof provider.resolveCustomEditor === 'function';
  if (!isText && !isCustom) {
    throw new Error(
      'registerCustomEditorProvider requires resolveCustomTextEditor or openCustomDocument/resolveCustomEditor'
    );
  }
  const token = {};
  const entry = {
    provider,
    options: options && typeof options === 'object' ? options : {},
    token,
  };
  customEditorProviders.set(id, entry);
  if (typeof bridge.registerCustomEditorProvider === 'function') {
    bridge.registerCustomEditorProvider(id, token);
  }
  return new Disposable(() => {
    const current = customEditorProviders.get(id);
    if (current && current.token === token) customEditorProviders.delete(id);
    if (typeof bridge.unregisterCustomEditorProvider === 'function') {
      bridge.unregisterCustomEditorProvider(id, token);
    }
  });
}

async function customEditorTextDocument(path) {
  const snapshot = typeof bridge.getDocument === 'function' ? bridge.getDocument(path) : undefined;
  if (snapshot) {
    const doc = documentFromSnapshot(snapshot);
    if (doc) return doc;
  }
  let text = '';
  try {
    text = await nodeFsPromises.readFile(path, 'utf8');
  } catch (_err) {
    // Missing/unreadable files still resolve as an empty document so the
    // provider can decide how to report the error.
  }
  const languageId = languageIdForPath(path);
  const diskSnapshot = { path, languageId, text, version: 1 };
  return documentFromSnapshot(diskSnapshot) || new TextDocument(diskSnapshot);
}

async function openCustomEditorApi(panelId, viewType, pathValue, title) {
  const id = String(viewType === undefined || viewType === null ? '' : viewType);
  const entry = customEditorProviders.get(id);
  if (!entry || !entry.provider) return false;
  const path = String(pathValue === undefined || pathValue === null ? '' : pathValue);
  if (!path) return false;
  const provider = entry.provider;
  const panelTitle =
    title === undefined || title === null || String(title) === ''
      ? nodePath.basename(path) || id
      : String(title);
  const panel = buildWebviewPanel(
    String(panelId),
    id,
    panelTitle,
    { viewColumn: ViewColumn.One },
    entry.options.webviewOptions && typeof entry.options.webviewOptions === 'object'
      ? entry.options.webviewOptions
      : {}
  );
  const tokenSource = new CancellationTokenSource();
  let releaseDocument;
  let cleaned = false;
  const cleanup = () => {
    if (cleaned) return;
    cleaned = true;
    try {
      tokenSource.cancel();
    } catch (_err) {
      // ignore
    }
    try {
      tokenSource.dispose();
    } catch (_err) {
      // ignore
    }
    if (releaseDocument) {
      const release = releaseDocument;
      releaseDocument = undefined;
      try {
        release();
      } catch (err) {
        try {
          bridge.log(`custom editor document dispose failed: ${err && err.stack ? err.stack : err}`);
        } catch (_err) {
          // ignore
        }
      }
    }
  };
  panel.onDidDispose(cleanup);
  try {
    if (typeof provider.resolveCustomTextEditor === 'function') {
      const document = await customEditorTextDocument(path);
      if (!document) throw new Error(`cannot open custom editor document: ${path}`);
      await Promise.resolve(
        provider.resolveCustomTextEditor(document, panel, tokenSource.token)
      );
    } else if (
      typeof provider.openCustomDocument === 'function' &&
      typeof provider.resolveCustomEditor === 'function'
    ) {
      const uri = Uri.file(path);
      const docKey = `${id}\u0000${path}`;
      let docEntry = customEditorDocuments.get(docKey);
      if (!docEntry) {
        const opened = await Promise.resolve(
          provider.openCustomDocument(
            uri,
            { backupId: undefined, untitledDocumentData: undefined },
            tokenSource.token
          )
        );
        if (!opened || typeof opened !== 'object') {
          throw new Error('openCustomDocument must return a document object');
        }
        docEntry = { document: opened, refs: 0 };
        customEditorDocuments.set(docKey, docEntry);
      }
      docEntry.refs += 1;
      const entryRef = docEntry;
      let released = false;
      releaseDocument = () => {
        if (released) return;
        released = true;
        const current = customEditorDocuments.get(docKey);
        if (!current || current !== entryRef) return;
        current.refs -= 1;
        if (current.refs > 0) return;
        customEditorDocuments.delete(docKey);
        if (current.document && typeof current.document.dispose === 'function') {
          current.document.dispose();
        }
      };
      await Promise.resolve(
        provider.resolveCustomEditor(docEntry.document, panel, tokenSource.token)
      );
    } else {
      throw new Error('custom editor provider has no resolver');
    }
  } catch (err) {
    try {
      bridge.log(`custom editor '${id}' failed: ${err && err.stack ? err.stack : err}`);
    } catch (_err) {
      // ignore
    }
    try {
      panel.dispose();
    } catch (_err) {
      // ignore
    }
    cleanup();
    return false;
  }
  return true;
}

const webviewViews = new Map();

function createWebviewViewApi(viewId) {
  const id = String(viewId);
  const receiveEmitter = new EventEmitter();
  const disposeEmitter = new EventEmitter();
  const visibilityEmitter = new EventEmitter();
  let html = '';
  let disposed = false;
  let visible = true;
  const webview = {
    options: {},
    cspSource: 'bucode-webview:',
    get html() {
      return html;
    },
    set html(value) {
      html = value === undefined || value === null ? '' : String(value);
      if (!disposed) bridge.updateWebviewView(id, html);
    },
    postMessage(message) {
      if (disposed) return Promise.resolve(false);
      return Promise.resolve(bridge.postWebviewViewMessage(id, message));
    },
    asWebviewUri(uri) {
      return uri;
    },
    onDidReceiveMessage: receiveEmitter.event,
  };
  const view = {
    viewType: id,
    webview,
    title: undefined,
    description: undefined,
    badge: undefined,
    get visible() {
      return visible && !disposed;
    },
    onDidDispose: disposeEmitter.event,
    onDidChangeVisibility: visibilityEmitter.event,
    show(_preserveFocus) {
      if (disposed) return;
      visible = true;
      bridge.showWebviewView(id);
      visibilityEmitter.fire();
    },
  };
  const controller = {
    view,
    fireMessage(message) {
      if (disposed) return;
      try {
        receiveEmitter.fire(message);
      } catch (err) {
        bridge.log(`webview view message listener failed: ${err && err.stack ? err.stack : err}`);
      }
    },
    fireDispose() {
      if (disposed) return;
      disposed = true;
      try {
        disposeEmitter.fire();
      } catch (err) {
        bridge.log(`webview view dispose listener failed: ${err && err.stack ? err.stack : err}`);
      }
    },
    dispose() {
      if (disposed) return;
      this.fireDispose();
      receiveEmitter.dispose();
      visibilityEmitter.dispose();
      disposeEmitter.dispose();
      if (webviewViews.get(id) === controller) webviewViews.delete(id);
    },
  };
  webviewViews.set(id, controller);
  return view;
}

function disposeWebviewViewApi(viewId) {
  const controller = webviewViews.get(String(viewId));
  if (controller) controller.dispose();
}

function fireWebviewViewMessage(viewId, message) {
  const controller = webviewViews.get(String(viewId));
  if (controller) controller.fireMessage(message);
}

function registerWebviewViewProvider(viewId, provider, options) {
  if (!provider || typeof provider !== 'object') {
    throw new Error('registerWebviewViewProvider requires a provider object');
  }
  const id = String(viewId);
  const token = {};
  bridge.registerWebviewViewProvider(
    id,
    provider,
    token,
    options && typeof options === 'object' ? options : {}
  );
  return new Disposable(() => {
    bridge.unregisterWebviewViewProvider(id, token);
    disposeWebviewViewApi(id);
  });
}

const uriHandlers = new Map(); // token -> provider

function registerUriHandler(provider) {
  if (!provider || typeof provider.handleUri !== 'function') {
    throw new Error('registerUriHandler requires a provider with handleUri');
  }
  const token = {};
  uriHandlers.set(token, provider);
  if (typeof bridge.registerUriHandler === 'function') {
    bridge.registerUriHandler(token);
  }
  return new Disposable(() => {
    uriHandlers.delete(token);
    if (typeof bridge.unregisterUriHandler === 'function') {
      bridge.unregisterUriHandler(token);
    }
  });
}

function fireUriHandler(uriValue) {
  if (uriHandlers.size === 0) return false;
  const uri = uriValue instanceof Uri ? uriValue : Uri.parse(String(uriValue));
  for (const provider of Array.from(uriHandlers.values())) {
    try {
      const result = provider.handleUri(uri);
      if (result && typeof result.then === 'function') {
        result.catch((err) => {
          try {
            bridge.log(`URI handler failed: ${err && err.stack ? err.stack : err}`);
          } catch (_err) {
            // ignore
          }
        });
      }
    } catch (err) {
      try {
        bridge.log(`URI handler failed: ${err && err.stack ? err.stack : err}`);
      } catch (_err) {
        // ignore
      }
    }
  }
  return true;
}

const progressSources = new Map();

function isCancellationTokenLike(value) {
  return Boolean(
    value &&
      typeof value === 'object' &&
      typeof value.isCancellationRequested === 'boolean' &&
      typeof value.onCancellationRequested === 'function'
  );
}

function messageActionRequest(level, message, rest) {
  const args = Array.isArray(rest) ? rest.slice() : [];
  let token;
  if (args.length > 0 && isCancellationTokenLike(args[args.length - 1])) {
    token = args.pop();
  }
  if (token && token.isCancellationRequested) return Promise.resolve(undefined);
  let options = {};
  let rawItems = args;
  if (
    args.length > 0 &&
    args[0] &&
    typeof args[0] === 'object' &&
    typeof args[0].title !== 'string'
  ) {
    options = args[0];
    rawItems = args.slice(1);
  }
  const items = rawItems.filter(
    (item) =>
      typeof item === 'string' ||
      (item && typeof item === 'object' && typeof item.title === 'string')
  );
  if (items.length === 0) {
    bridge.send({ type: 'message', level, text: String(message) });
    return Promise.resolve(undefined);
  }
  const normalized = items.map((item) =>
    typeof item === 'string'
      ? { label: item, description: '', detail: '', picked: false, isCloseAffordance: false }
      : {
          label: String(item.title),
          description: '',
          detail: '',
          picked: false,
          isCloseAffordance: !!item.isCloseAffordance,
        }
  );
  const payload = {
    level,
    message: String(message),
    title: typeof options.detail === 'string' ? options.detail : '',
    items: normalized,
    options: {
      modal: !!options.modal,
      detail: typeof options.detail === 'string' ? options.detail : '',
    },
  };
  return bridge.uiRequest('message', payload, token).then((value) => {
    if (token && token.isCancellationRequested) return undefined;
    if (value === null || value === undefined) return undefined;
    const index = Number(value);
    if (!Number.isInteger(index) || index < 0 || index >= items.length) return undefined;
    const chosen = items[index];
    if (chosen && typeof chosen === 'object' && chosen.isCloseAffordance) return undefined;
    return chosen;
  });
}

function normalizeQuickPickItem(item) {
  if (typeof item === 'string') {
    return { label: item, description: '', detail: '', picked: false };
  }
  if (!item || typeof item !== 'object') {
    return { label: '', description: '', detail: '', picked: false };
  }
  let label = item.label;
  if (label && typeof label === 'object') label = label.label;
  return {
    label: label === undefined || label === null ? '' : String(label),
    description:
      item.description === undefined || item.description === null ? '' : String(item.description),
    detail: item.detail === undefined || item.detail === null ? '' : String(item.detail),
    picked: !!item.picked,
  };
}

function showQuickPickImpl(itemsOrPromise, options, token) {
  if (token && token.isCancellationRequested) return Promise.resolve(undefined);
  const opts = options && typeof options === 'object' ? options : {};
  return Promise.resolve(itemsOrPromise).then((resolved) => {
    const rawItems = Array.isArray(resolved) ? resolved : [];
    if (rawItems.length === 0) return undefined;
    if (token && token.isCancellationRequested) return undefined;
    const payload = {
      title: typeof opts.title === 'string' ? opts.title : '',
      placeholder: typeof opts.placeHolder === 'string' ? opts.placeHolder : '',
      canPickMany: !!opts.canPickMany,
      items: rawItems.map(normalizeQuickPickItem),
      options: {
        matchOnDescription: !!opts.matchOnDescription,
        matchOnDetail: !!opts.matchOnDetail,
        ignoreFocusOut: !!opts.ignoreFocusOut,
      },
    };
    return bridge.uiRequest('quickPick', payload, token).then((value) => {
      if (token && token.isCancellationRequested) return undefined;
      if (opts.canPickMany) {
        if (!Array.isArray(value)) return undefined;
        const chosen = [];
        for (const rawIndex of value) {
          const index = Number(rawIndex);
          if (Number.isInteger(index) && index >= 0 && index < rawItems.length) {
            chosen.push(rawItems[index]);
          }
        }
        return chosen;
      }
      if (value === null || value === undefined) return undefined;
      const index = Number(value);
      if (!Number.isInteger(index) || index < 0 || index >= rawItems.length) return undefined;
      return rawItems[index];
    });
  });
}

function showInputBoxImpl(options, token) {
  const opts = options && typeof options === 'object' ? options : {};
  let value = typeof opts.value === 'string' ? opts.value : '';
  let validationMessage = '';
  const run = () => {
    if (token && token.isCancellationRequested) return Promise.resolve(undefined);
    const payload = {
      title: typeof opts.title === 'string' ? opts.title : '',
      prompt: typeof opts.prompt === 'string' ? opts.prompt : '',
      placeholder: typeof opts.placeHolder === 'string' ? opts.placeHolder : '',
      value,
      password: !!opts.password,
      validationMessage,
      options: { ignoreFocusOut: !!opts.ignoreFocusOut },
    };
    return bridge.uiRequest('inputBox', payload, token).then(async (response) => {
      if (token && token.isCancellationRequested) return undefined;
      if (response === null || response === undefined) return undefined;
      value = String(response);
      if (typeof opts.validateInput === 'function') {
        let problem;
        try {
          problem = await opts.validateInput(value);
        } catch (err) {
          problem = err && err.message ? err.message : String(err);
        }
        if (token && token.isCancellationRequested) return undefined;
        if (typeof problem === 'string' && problem.length > 0) {
          validationMessage = problem;
          return run();
        }
      }
      return value;
    });
  };
  return run();
}

function dialogDefaultValue(options, root, fallbackName) {
  const opts = options && typeof options === 'object' ? options : {};
  if (opts.defaultUri) {
    const explicit = pathOfUriOrPath(opts.defaultUri);
    if (explicit) return explicit;
  }
  if (root) {
    if (fallbackName) return nodePath.join(root, fallbackName);
    return root;
  }
  return '';
}

function showOpenDialogImpl(options, token) {
  if (token && token.isCancellationRequested) return Promise.resolve(undefined);
  const opts = options && typeof options === 'object' ? options : {};
  const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
  const canSelectFolders = opts.canSelectFolders !== undefined ? !!opts.canSelectFolders : false;
  const canSelectFiles = opts.canSelectFiles !== undefined ? !!opts.canSelectFiles : !canSelectFolders;
  const canSelectMany = !!opts.canSelectMany;
  const payload = {
    title: typeof opts.title === 'string' && opts.title ? opts.title : 'Open',
    message: typeof opts.openLabel === 'string' ? opts.openLabel : '',
    placeholder:
      canSelectFolders && !canSelectFiles
        ? 'Enter a folder path'
        : canSelectMany
          ? 'Enter one or more paths (comma separated)'
          : 'Enter a file path',
    value: dialogDefaultValue(opts, root),
    options: {
      canSelectFiles,
      canSelectFolders,
      canSelectMany,
      filters: opts.filters || undefined,
    },
  };
  return bridge.uiRequest('openDialog', payload, token).then((result) => {
    if (token && token.isCancellationRequested) return undefined;
    if (result === null || result === undefined) return undefined;
    let paths = Array.isArray(result) ? result : [result];
    paths = paths.map((p) => String(p).trim()).filter(Boolean);
    if (paths.length === 0) return undefined;
    if (!canSelectMany) paths = paths.slice(0, 1);
    return paths.map((p) => Uri.file(p));
  });
}

function showSaveDialogImpl(options, token) {
  if (token && token.isCancellationRequested) return Promise.resolve(undefined);
  const opts = options && typeof options === 'object' ? options : {};
  const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
  const fallback =
    opts.defaultUri && typeof opts.defaultUri === 'object' && typeof opts.defaultUri.path === 'string'
      ? nodePath.basename(opts.defaultUri.path)
      : 'untitled';
  const payload = {
    title: typeof opts.title === 'string' && opts.title ? opts.title : 'Save As',
    message: typeof opts.saveLabel === 'string' ? opts.saveLabel : '',
    placeholder: 'Enter a file path',
    value: dialogDefaultValue(opts, root, fallback),
    options: { filters: opts.filters || undefined },
  };
  return bridge.uiRequest('saveDialog', payload, token).then((result) => {
    if (token && token.isCancellationRequested) return undefined;
    if (result === null || result === undefined) return undefined;
    const pathValue = String(result).trim();
    if (!pathValue) return undefined;
    return Uri.file(pathValue);
  });
}

function createQuickPickImpl() {
  let disposed = false;
  let visible = false;
  let items = [];
  let activeItems = [];
  let selectedItems = [];
  let value = '';
  let placeholder;
  let prompt;
  let busy = false;
  let enabled = true;
  let canSelectMany = false;
  let matchOnDescription = false;
  let matchOnDetail = false;
  let keepScrollPosition = false;
  let activeRequest = 0;
  let showTokenSource = null;
  const buttons = [];
  const onDidChangeValue = new EventEmitter();
  const onDidChangeActive = new EventEmitter();
  const onDidChangeSelection = new EventEmitter();
  const onDidAccept = new EventEmitter();
  const onDidHide = new EventEmitter();
  const onDidTriggerButton = new EventEmitter();
  const onDidTriggerItemButton = new EventEmitter();

  const cancelActiveRequest = () => {
    activeRequest++;
    const source = showTokenSource;
    showTokenSource = null;
    if (!source) return;
    try {
      source.cancel();
    } catch (_err) {
      // ignore
    }
    try {
      source.dispose();
    } catch (_err) {
      // ignore
    }
  };

  const hide = () => {
    if (!visible) return;
    visible = false;
    cancelActiveRequest();
    onDidHide.fire();
  };

  const pick = {
    get value() {
      return value;
    },
    set value(v) {
      value = v === undefined || v === null ? '' : String(v);
    },
    get placeholder() {
      return placeholder;
    },
    set placeholder(v) {
      placeholder = v === undefined || v === null ? undefined : String(v);
    },
    get prompt() {
      return prompt;
    },
    set prompt(v) {
      prompt = v === undefined || v === null ? undefined : String(v);
    },
    get busy() {
      return busy;
    },
    set busy(v) {
      busy = !!v;
    },
    get enabled() {
      return enabled;
    },
    set enabled(v) {
      enabled = !!v;
    },
    get items() {
      return items;
    },
    set items(v) {
      items = Array.isArray(v) ? v.slice() : [];
    },
    get canSelectMany() {
      return canSelectMany;
    },
    set canSelectMany(v) {
      canSelectMany = !!v;
    },
    get matchOnDescription() {
      return matchOnDescription;
    },
    set matchOnDescription(v) {
      matchOnDescription = !!v;
    },
    get matchOnDetail() {
      return matchOnDetail;
    },
    set matchOnDetail(v) {
      matchOnDetail = !!v;
    },
    get keepScrollPosition() {
      return keepScrollPosition;
    },
    set keepScrollPosition(v) {
      keepScrollPosition = !!v;
    },
    get buttons() {
      return buttons;
    },
    set buttons(v) {
      buttons.length = 0;
      if (Array.isArray(v)) buttons.push(...v);
    },
    get activeItems() {
      return activeItems;
    },
    set activeItems(v) {
      activeItems = Array.isArray(v) ? v.slice() : [];
    },
    get selectedItems() {
      return selectedItems;
    },
    set selectedItems(v) {
      selectedItems = Array.isArray(v) ? v.slice() : [];
    },
    onDidChangeValue: onDidChangeValue.event,
    onDidChangeActive: onDidChangeActive.event,
    onDidChangeSelection: onDidChangeSelection.event,
    onDidAccept: onDidAccept.event,
    onDidHide: onDidHide.event,
    onDidTriggerButton: onDidTriggerButton.event,
    onDidTriggerItemButton: onDidTriggerItemButton.event,
    show() {
      if (disposed || visible) return;
      visible = true;
      const requestId = ++activeRequest;
      const source = new CancellationTokenSource();
      showTokenSource = source;
      const rawItems = items.slice();
      const payload = {
        title: '',
        placeholder: typeof placeholder === 'string' ? placeholder : '',
        canPickMany: canSelectMany,
        items: rawItems.map(normalizeQuickPickItem),
        options: { matchOnDescription, matchOnDetail },
      };
      let request;
      try {
        request = bridge.uiRequest('quickPick', payload, source.token);
      } catch (err) {
        request = Promise.reject(err);
      }
      Promise.resolve(request)
        .then((response) => {
          if (
            disposed ||
            !visible ||
            requestId !== activeRequest ||
            source.token.isCancellationRequested
          ) {
            return;
          }
          if (response === null || response === undefined) {
            hide();
            return;
          }
          const chosen = [];
          const pushIndex = (raw) => {
            const index = Number(raw);
            if (Number.isInteger(index) && index >= 0 && index < rawItems.length) {
              chosen.push(rawItems[index]);
            }
          };
          if (canSelectMany) {
            if (Array.isArray(response)) response.forEach(pushIndex);
            else pushIndex(response);
          } else if (Array.isArray(response)) {
            response.forEach(pushIndex);
          } else {
            pushIndex(response);
          }
          if (chosen.length > 0) {
            selectedItems = chosen.slice();
            activeItems = chosen.slice(0, 1);
            onDidChangeSelection.fire(selectedItems.slice());
            onDidChangeActive.fire(activeItems.slice());
          }
          onDidAccept.fire();
          hide();
        })
        .catch((err) => {
          if (requestId !== activeRequest) return;
          try {
            bridge.log(`quick pick request failed: ${err && err.stack ? err.stack : err}`);
          } catch (_err) {
            // ignore
          }
          hide();
        })
        .finally(() => {
          if (showTokenSource === source) showTokenSource = null;
          try {
            source.dispose();
          } catch (_err) {
            // ignore
          }
        });
    },
    hide,
    dispose() {
      if (disposed) return;
      hide();
      cancelActiveRequest();
      disposed = true;
      for (const emitter of [
        onDidChangeValue,
        onDidChangeActive,
        onDidChangeSelection,
        onDidAccept,
        onDidHide,
        onDidTriggerButton,
        onDidTriggerItemButton,
      ]) {
        try {
          emitter.dispose();
        } catch (_err) {
          // ignore
        }
      }
    },
  };
  return pick;
}

function createInputBoxImpl() {
  let disposed = false;
  let visible = false;
  let value = '';
  let placeholder;
  let prompt;
  let password = false;
  let busy = false;
  let enabled = true;
  let valueSelection;
  let validationMessage;
  let activeRequest = 0;
  let showTokenSource = null;
  const buttons = [];
  const onDidChangeValue = new EventEmitter();
  const onDidAccept = new EventEmitter();
  const onDidHide = new EventEmitter();
  const onDidTriggerButton = new EventEmitter();

  const cancelActiveRequest = () => {
    activeRequest++;
    const source = showTokenSource;
    showTokenSource = null;
    if (!source) return;
    try {
      source.cancel();
    } catch (_err) {
      // ignore
    }
    try {
      source.dispose();
    } catch (_err) {
      // ignore
    }
  };

  const hide = () => {
    if (!visible) return;
    visible = false;
    cancelActiveRequest();
    onDidHide.fire();
  };

  const box = {
    get value() {
      return value;
    },
    set value(v) {
      value = v === undefined || v === null ? '' : String(v);
    },
    get valueSelection() {
      return valueSelection;
    },
    set valueSelection(v) {
      valueSelection = Array.isArray(v) ? [Number(v[0]) || 0, Number(v[1]) || 0] : undefined;
    },
    get placeholder() {
      return placeholder;
    },
    set placeholder(v) {
      placeholder = v === undefined || v === null ? undefined : String(v);
    },
    get prompt() {
      return prompt;
    },
    set prompt(v) {
      prompt = v === undefined || v === null ? undefined : String(v);
    },
    get password() {
      return password;
    },
    set password(v) {
      password = !!v;
    },
    get validationMessage() {
      return validationMessage;
    },
    set validationMessage(v) {
      validationMessage = v === undefined || v === null ? undefined : v;
    },
    get busy() {
      return busy;
    },
    set busy(v) {
      busy = !!v;
    },
    get enabled() {
      return enabled;
    },
    set enabled(v) {
      enabled = !!v;
    },
    get buttons() {
      return buttons;
    },
    set buttons(v) {
      buttons.length = 0;
      if (Array.isArray(v)) buttons.push(...v);
    },
    onDidChangeValue: onDidChangeValue.event,
    onDidAccept: onDidAccept.event,
    onDidHide: onDidHide.event,
    onDidTriggerButton: onDidTriggerButton.event,
    show() {
      if (disposed || visible) return;
      visible = true;
      const requestId = ++activeRequest;
      const source = new CancellationTokenSource();
      showTokenSource = source;
      let message = '';
      if (typeof validationMessage === 'string') message = validationMessage;
      else if (validationMessage && typeof validationMessage.message === 'string') {
        message = validationMessage.message;
      }
      const payload = {
        title: '',
        prompt: typeof prompt === 'string' ? prompt : '',
        placeholder: typeof placeholder === 'string' ? placeholder : '',
        value,
        password,
        validationMessage: message,
        options: {},
      };
      let request;
      try {
        request = bridge.uiRequest('inputBox', payload, source.token);
      } catch (err) {
        request = Promise.reject(err);
      }
      Promise.resolve(request)
        .then((response) => {
          if (
            disposed ||
            !visible ||
            requestId !== activeRequest ||
            source.token.isCancellationRequested
          ) {
            return;
          }
          if (response === null || response === undefined) {
            hide();
            return;
          }
          value = String(response);
          onDidAccept.fire();
          hide();
        })
        .catch((err) => {
          if (requestId !== activeRequest) return;
          try {
            bridge.log(`input box request failed: ${err && err.stack ? err.stack : err}`);
          } catch (_err) {
            // ignore
          }
          hide();
        })
        .finally(() => {
          if (showTokenSource === source) showTokenSource = null;
          try {
            source.dispose();
          } catch (_err) {
            // ignore
          }
        });
    },
    hide,
    dispose() {
      if (disposed) return;
      hide();
      cancelActiveRequest();
      disposed = true;
      for (const emitter of [onDidChangeValue, onDidAccept, onDidHide, onDidTriggerButton]) {
        try {
          emitter.dispose();
        } catch (_err) {
          // ignore
        }
      }
    },
  };
  return box;
}

class TerminalProfile {
  constructor(options) {
    this.options = options;
  }
}

const TerminalExitReason = {
  Unknown: 0,
  Shutdown: 1,
  Process: 2,
  User: 3,
  Extension: 4,
};

const terminals = [];
const ptyTerminals = new Map(); // terminal id -> Terminal with Pseudoterminal
let activeTerminal;
const onDidOpenTerminalEmitter = new EventEmitter();
const onDidCloseTerminalEmitter = new EventEmitter();
const onDidChangeActiveTerminalEmitter = new EventEmitter();
const onDidChangeTerminalStateEmitter = new EventEmitter();
const onDidStartTerminalShellExecutionEmitter = new EventEmitter();
const onDidEndTerminalShellExecutionEmitter = new EventEmitter();
const onDidChangeTerminalShellIntegrationEmitter = new EventEmitter();

class Terminal {
  constructor(options) {
    const opts =
      typeof options === 'string'
        ? { name: options }
        : options && typeof options === 'object'
          ? options
          : {};
    const pty =
      opts.pty && typeof opts.pty === 'object' && typeof opts.pty.open === 'function'
        ? opts.pty
        : undefined;
    this._id = typeof bridge.nextId === 'function' ? bridge.nextId() : Date.now();
    this.name = typeof opts.name === 'string' && opts.name ? opts.name : 'terminal';
    this.creationOptions = opts;
    this.processId = Promise.resolve(undefined);
    this.exitStatus = undefined;
    this.state = { isInteractedWith: false };
    this.shellIntegration = undefined;
    this._pty = pty;
    this._ptyOpen = false;
    this._ptyInputQueue = [];
    this._disposed = false;
    this._disposing = false;
    this._closeEmitter = new EventEmitter();
    this._stateEmitter = new EventEmitter();
    this.onDidClose = this._closeEmitter.event;
    this.onDidChangeTerminalState = this._stateEmitter.event;

    if (pty) {
      this._bridgeOptions = { name: this.name, pty: true };
      this._bindPtyEvents(pty);
      ptyTerminals.set(this._id, this);
    } else {
      const cwd = opts.cwd ? pathOfUriOrPath(opts.cwd) : undefined;
      let shellPath;
      let shellArgs = [];
      if (typeof opts.shellPath === 'string') shellPath = opts.shellPath;
      else if (opts.shell && typeof opts.shell === 'object' && typeof opts.shell.path === 'string') {
        shellPath = opts.shell.path;
      }
      if (Array.isArray(opts.shellArgs)) shellArgs = opts.shellArgs.map(String);
      else if (opts.shell && typeof opts.shell === 'object' && Array.isArray(opts.shell.args)) {
        shellArgs = opts.shell.args.map(String);
      }
      const env = {};
      if (opts.env && typeof opts.env === 'object') {
        for (const [key, value] of Object.entries(opts.env)) {
          if (value !== undefined && value !== null) env[key] = String(value);
        }
      }
      this._bridgeOptions = {
        name: this.name,
        cwd,
        shellPath: typeof shellPath === 'string' ? shellPath : undefined,
        shellArgs,
        env,
      };
    }
    if (typeof bridge.terminalCreate === 'function') {
      bridge.terminalCreate(this._id, this._bridgeOptions);
    }
    terminals.push(this);
    activeTerminal = this;
    onDidOpenTerminalEmitter.fire(this);
    onDidChangeActiveTerminalEmitter.fire(this);
  }
  _bindPtyEvents(pty) {
    if (typeof pty.onDidWrite === 'function') {
      try {
        pty.onDidWrite((data) => {
          if (this._disposed || !this._ptyOpen) return;
          if (typeof bridge.terminalPtyWrite === 'function') {
            bridge.terminalPtyWrite(
              this._id,
              data === undefined || data === null ? '' : String(data)
            );
          }
        });
      } catch (err) {
        try {
          bridge.log(`terminal pty onDidWrite failed: ${err && err.stack ? err.stack : err}`);
        } catch (_err) {
          // ignore
        }
      }
    }
    if (typeof pty.onDidClose === 'function') {
      try {
        pty.onDidClose((code) => {
          if (this._disposed || this._disposing || !this._ptyOpen) return;
          const exitCode = typeof code === 'number' && Number.isFinite(code) ? code : undefined;
          this._finishClose({
            code: exitCode,
            reason: TerminalExitReason.Process,
            notifyParent: true,
          });
        });
      } catch (err) {
        try {
          bridge.log(`terminal pty onDidClose failed: ${err && err.stack ? err.stack : err}`);
        } catch (_err) {
          // ignore
        }
      }
    }
    if (typeof pty.onDidChangeName === 'function') {
      try {
        pty.onDidChangeName((name) => {
          if (this._disposed) return;
          if (typeof name === 'string' && name) this.name = name;
        });
      } catch (_err) {
        // ignore
      }
    }
  }
  _openPty(rows, cols) {
    if (!this._pty || this._ptyOpen || this._disposed || this._disposing) return;
    const columns = Math.max(1, Number(cols) || 80);
    const numRows = Math.max(1, Number(rows) || 24);
    this._ptyOpen = true;
    try {
      this._pty.open({ columns, rows: numRows });
    } catch (err) {
      try {
        bridge.log(`terminal pty open failed: ${err && err.stack ? err.stack : err}`);
      } catch (_err) {
        // ignore
      }
    }
    const queued = this._ptyInputQueue;
    this._ptyInputQueue = [];
    for (const data of queued) this._ptyHandleInput(data);
  }
  _resizePty(rows, cols) {
    if (!this._pty || !this._ptyOpen || this._disposed) return;
    if (typeof this._pty.setDimensions !== 'function') return;
    const dimensions = {
      columns: Math.max(1, Number(cols) || 80),
      rows: Math.max(1, Number(rows) || 24),
    };
    try {
      this._pty.setDimensions(dimensions);
    } catch (err) {
      try {
        bridge.log(`terminal pty setDimensions failed: ${err && err.stack ? err.stack : err}`);
      } catch (_err) {
        // ignore
      }
    }
  }
  _ptyInput(data) {
    if (!this._pty || this._disposed || this._disposing) return;
    const text = String(data === undefined || data === null ? '' : data);
    if (!this._ptyOpen) {
      this._ptyInputQueue.push(text);
      return;
    }
    this._ptyHandleInput(text);
  }
  _ptyHandleInput(text) {
    if (!this._pty || !this._ptyOpen || this._disposed) return;
    if (typeof this._pty.handleInput !== 'function') return;
    try {
      this._pty.handleInput(text);
    } catch (err) {
      try {
        bridge.log(`terminal pty handleInput failed: ${err && err.stack ? err.stack : err}`);
      } catch (_err) {
        // ignore
      }
    }
  }
  _closeFromParent() {
    if (!this._pty || this._disposed || this._disposing) return;
    this._disposing = true;
    try {
      if (this._ptyOpen && typeof this._pty.close === 'function') this._pty.close();
    } catch (err) {
      try {
        bridge.log(`terminal pty close failed: ${err && err.stack ? err.stack : err}`);
      } catch (_err) {
        // ignore
      }
    }
    if (!this._disposed) {
      this._finishClose({
        code: undefined,
        reason: TerminalExitReason.User,
        notifyParent: false,
      });
    }
    this._disposing = false;
  }
  _finishClose({ code, reason, notifyParent }) {
    if (this._disposed) return;
    this._disposed = true;
    this._ptyOpen = false;
    if (!this.exitStatus) this.exitStatus = { code, reason };
    ptyTerminals.delete(this._id);
    if (notifyParent && typeof bridge.terminalPtyExit === 'function') {
      bridge.terminalPtyExit(this._id, code);
    }
    const idx = terminals.indexOf(this);
    if (idx >= 0) terminals.splice(idx, 1);
    const wasActive = activeTerminal === this;
    if (wasActive) activeTerminal = terminals.length > 0 ? terminals[terminals.length - 1] : undefined;
    try {
      this._closeEmitter.fire(this);
    } catch (_err) {
      // ignore listener failures
    }
    this._stateEmitter.dispose();
    onDidCloseTerminalEmitter.fire(this);
    if (wasActive) onDidChangeActiveTerminalEmitter.fire(activeTerminal);
  }
  _markInteracted() {
    if (this.state.isInteractedWith) return;
    this.state.isInteractedWith = true;
    this._stateEmitter.fire(this);
    onDidChangeTerminalStateEmitter.fire(this);
  }
  sendText(text, addNewline) {
    if (this._disposed) return;
    this._markInteracted();
    if (this._pty) {
      const raw = text === undefined || text === null ? '' : String(text);
      this._ptyInput(addNewline === false ? raw : `${raw}\r`);
      return;
    }
    if (typeof bridge.terminalSendText === 'function') {
      bridge.terminalSendText(this._id, text, addNewline !== false);
    }
  }
  show(preserveFocus) {
    if (this._disposed) return;
    this._markInteracted();
    activeTerminal = this;
    if (typeof bridge.terminalShow === 'function') {
      bridge.terminalShow(this._id, !!preserveFocus);
    }
    onDidChangeActiveTerminalEmitter.fire(this);
  }
  hide() {
    if (this._disposed) return;
    if (typeof bridge.terminalHide === 'function') bridge.terminalHide(this._id);
  }
  dispose() {
    if (this._disposed || this._disposing) return;
    this._disposing = true;
    if (this._pty && this._ptyOpen) {
      try {
        if (typeof this._pty.close === 'function') this._pty.close();
      } catch (err) {
        try {
          bridge.log(`terminal pty dispose close failed: ${err && err.stack ? err.stack : err}`);
        } catch (_err) {
          // ignore
        }
      }
    }
    if (!this.exitStatus) {
      this.exitStatus = { code: undefined, reason: TerminalExitReason.Extension };
    }
    if (typeof bridge.terminalDispose === 'function') bridge.terminalDispose(this._id);
    this._finishClose({
      code: undefined,
      reason: TerminalExitReason.Extension,
      notifyParent: false,
    });
    this._disposing = false;
  }
}

function openTerminalPty(id, rows, cols) {
  const terminal = ptyTerminals.get(Number(id));
  if (terminal) terminal._openPty(rows, cols);
}

function inputTerminalPty(id, data) {
  const terminal = ptyTerminals.get(Number(id));
  if (terminal) terminal._ptyInput(data);
}

function resizeTerminalPty(id, rows, cols) {
  const terminal = ptyTerminals.get(Number(id));
  if (terminal) terminal._resizePty(rows, cols);
}

function closeTerminalPty(id) {
  const terminal = ptyTerminals.get(Number(id));
  if (terminal) terminal._closeFromParent();
}

const bridgeTaskProviders = [];
let taskProviderCounter = 0;
let nextBridgeTaskExecutionId = 1;
const bridgeTaskExecutions = [];
const taskCustomPtys = new Map();
const pendingTaskEnds = new Map();
const onDidStartTaskEmitter = new EventEmitter();
const onDidEndTaskEmitter = new EventEmitter();
const onDidStartTaskProcessEmitter = new EventEmitter();
const onDidEndTaskProcessEmitter = new EventEmitter();

function normalizeTaskEnv(env) {
  const out = {};
  if (env && typeof env === 'object' && !Array.isArray(env)) {
    for (const [key, value] of Object.entries(env)) {
      if (value !== undefined && value !== null) out[String(key)] = String(value);
    }
  }
  return out;
}

function taskProblemPayload(task, cwd) {
  const rawMatchers = Array.isArray(task.problemMatchers) ? task.problemMatchers : [];
  const matchers = [];
  for (const value of rawMatchers) {
    if (typeof value === 'string') {
      matchers.push(value);
    } else if (value && typeof value === 'object') {
      const name =
        typeof value.name === 'string' && value.name
          ? value.name
          : typeof value.owner === 'string' && value.owner
            ? value.owner
            : 'task';
      matchers.push(name);
    }
  }
  const defs =
    rawMatchers.length > 0 && typeof bridge.resolveProblemMatchers === 'function'
      ? bridge.resolveProblemMatchers(rawMatchers, cwd)
      : [];
  return {
    isBackground: Boolean(task.isBackground),
    problemMatchers: matchers,
    problemMatcherDefs: defs,
  };
}

function taskPayload(task) {
  if (!task || typeof task !== 'object') return null;
  const execution = task.execution;
  if (!execution || typeof execution !== 'object') return null;
  const name = task.name === undefined || task.name === null ? 'Task' : String(task.name);
  const source = task.source === undefined || task.source === null ? 'extension' : String(task.source);
  const isCustom =
    execution instanceof CustomExecution ||
    (typeof execution.callback === 'function' &&
      execution.process === undefined &&
      execution.command === undefined &&
      execution.commandLine === undefined);
  if (isCustom) {
    return {
      name,
      source,
      kind: 'custom',
      ...taskProblemPayload(task, undefined),
    };
  }
  if (typeof execution.process === 'string') {
    const options =
      execution.options && typeof execution.options === 'object' ? execution.options : {};
    const cwd = options.cwd ? pathOfUriOrPath(options.cwd) || String(options.cwd) : undefined;
    return {
      name,
      source,
      kind: 'process',
      process: execution.process,
      args: Array.isArray(execution.args) ? execution.args.map((arg) => String(arg)) : [],
      cwd,
      env: normalizeTaskEnv(options.env),
      ...taskProblemPayload(task, cwd),
    };
  }
  if (execution.commandLine !== undefined || execution.command !== undefined) {
    const options =
      execution.options && typeof execution.options === 'object' ? execution.options : {};
    const args = Array.isArray(execution.args)
      ? execution.args.map((arg) =>
          arg && typeof arg === 'object' && arg.value !== undefined ? String(arg.value) : String(arg)
        )
      : [];
    const unwrapCommand = (value) =>
      value && typeof value === 'object' && value.value !== undefined
        ? String(value.value)
        : String(value);
    const cwd = options.cwd ? pathOfUriOrPath(options.cwd) || String(options.cwd) : undefined;
    return {
      name,
      source,
      kind: 'shell',
      commandLine:
        execution.commandLine !== undefined && execution.commandLine !== null
          ? unwrapCommand(execution.commandLine)
          : undefined,
      command:
        execution.command !== undefined && execution.command !== null
          ? unwrapCommand(execution.command)
          : undefined,
      args,
      cwd,
      env: normalizeTaskEnv(options.env),
      shellPath: typeof options.shellPath === 'string' ? options.shellPath : undefined,
      shellArgs: Array.isArray(options.shellArgs) ? options.shellArgs.map((arg) => String(arg)) : [],
      ...taskProblemPayload(task, cwd),
    };
  }
  return null;
}

function finishTaskExecution(execution, exitCode) {
  if (execution && execution._pty && !execution._ptyClosed) {
    execution._ptyClosed = true;
    try {
      if (typeof execution._pty.close === 'function') execution._pty.close();
    } catch (_err) {
      // ignore pty close errors
    }
  }
  if (execution) {
    if (execution._ptyWriteSub && typeof execution._ptyWriteSub.dispose === 'function') {
      try {
        execution._ptyWriteSub.dispose();
      } catch (_err) {
        // ignore
      }
    }
    if (execution._ptyCloseSub && typeof execution._ptyCloseSub.dispose === 'function') {
      try {
        execution._ptyCloseSub.dispose();
      } catch (_err) {
        // ignore
      }
    }
    taskCustomPtys.delete(execution._id);
  }
  const index = bridgeTaskExecutions.indexOf(execution);
  if (index >= 0) bridgeTaskExecutions.splice(index, 1);
  try {
    onDidEndTaskProcessEmitter.fire({
      execution,
      exitCode: typeof exitCode === 'number' ? exitCode : undefined,
    });
  } catch (_err) {
    // ignore listener errors
  }
  try {
    onDidEndTaskEmitter.fire({ execution });
  } catch (_err) {
    // ignore listener errors
  }
}

function handleTaskEnded(executionId, exitCode) {
  const id = String(executionId === undefined || executionId === null ? '' : executionId);
  const execution = bridgeTaskExecutions.find((entry) => entry._id === id);
  if (!execution) {
    pendingTaskEnds.set(id, exitCode);
    return;
  }
  finishTaskExecution(execution, exitCode);
}

const bridgeTasks = {
  registerTaskProvider(type, provider) {
    if (!provider || typeof provider !== 'object') {
      throw new Error('task provider must be an object');
    }
    const types = Array.isArray(type) ? type.map((value) => String(value)) : [String(type)];
    const token = ++taskProviderCounter;
    for (const value of types) bridgeTaskProviders.push({ type: value, provider, token });
    return new Disposable(() => {
      for (let i = bridgeTaskProviders.length - 1; i >= 0; i--) {
        if (bridgeTaskProviders[i].token === token) bridgeTaskProviders.splice(i, 1);
      }
    });
  },
  async fetchTasks(filter) {
    const filterType = filter && typeof filter === 'object' ? filter.type : filter;
    const allowed =
      filterType === undefined || filterType === null
        ? null
        : Array.isArray(filterType)
          ? filterType.map((value) => String(value))
          : [String(filterType)];
    const out = [];
    for (const entry of bridgeTaskProviders.slice()) {
      if (allowed && !allowed.includes(entry.type)) continue;
      const provider = entry.provider;
      if (!provider || typeof provider.provideTasks !== 'function') continue;
      const source = new CancellationTokenSource();
      try {
        let list = await provider.provideTasks(source.token);
        if (!Array.isArray(list)) continue;
        for (let task of list) {
          if (task && typeof provider.resolveTask === 'function') {
            try {
              const resolved = await provider.resolveTask(task, source.token);
              if (resolved) task = resolved;
            } catch (err) {
              bridge.log(`task resolve failed: ${err && err.stack ? err.stack : err}`);
            }
          }
          if (task) out.push(task);
        }
      } catch (err) {
        bridge.log(`task provider failed: ${err && err.stack ? err.stack : err}`);
      }
    }
    return out;
  },
  async executeTask(task) {
    let customPty = null;
    if (task && task.execution instanceof CustomExecution) {
      const callback = task.execution.callback;
      if (typeof callback !== 'function') {
        throw new Error('CustomExecution requires a callback');
      }
      customPty = await callback(task.definition && typeof task.definition === 'object' ? task.definition : {});
      if (!customPty || typeof customPty !== 'object') {
        throw new Error('CustomExecution callback must return a Pseudoterminal');
      }
    }
    const payload = taskPayload(task);
    if (!payload) {
      throw new Error('executeTask requires a task with ShellExecution, ProcessExecution or CustomExecution');
    }
    if (!bridge.requestTask) throw new Error('task execution is not available');
    const executionId = `task-exec-${nextBridgeTaskExecutionId++}`;
    const execution = new TaskExecution(task, executionId);
    if (customPty) execution._pty = customPty;
    const result = await bridge.requestTask(executionId, payload);
    if (!result || result.ok === false) {
      throw new Error((result && result.error) || 'task failed to start');
    }
    bridgeTaskExecutions.push(execution);
    try {
      onDidStartTaskEmitter.fire({ execution });
    } catch (_err) {
      // ignore listener errors
    }
    if (customPty) {
      taskCustomPtys.set(executionId, execution);
      if (typeof customPty.onDidWrite === 'function') {
        execution._ptyWriteSub = customPty.onDidWrite((data) => {
          if (bridge.taskOutput) {
            bridge.taskOutput(executionId, data === undefined || data === null ? '' : String(data));
          }
        });
      }
      if (typeof customPty.onDidClose === 'function') {
        execution._ptyCloseSub = customPty.onDidClose((code) => {
          if (execution._ptyClosed) return;
          execution._ptyClosed = true;
          if (bridge.taskClose) {
            bridge.taskClose(executionId, typeof code === 'number' ? code : undefined);
          }
        });
      }
      try {
        if (typeof customPty.open === 'function') customPty.open(undefined);
      } catch (err) {
        bridge.log(`custom task open failed: ${err && err.stack ? err.stack : err}`);
        if (!execution._ptyClosed) {
          execution._ptyClosed = true;
          if (bridge.taskClose) bridge.taskClose(executionId, 1);
        }
      }
    }
    if (pendingTaskEnds.has(executionId)) {
      const exitCode = pendingTaskEnds.get(executionId);
      pendingTaskEnds.delete(executionId);
      if (bridgeTaskExecutions.includes(execution)) finishTaskExecution(execution, exitCode);
    }
    return execution;
  },
  get taskExecutions() {
    return bridgeTaskExecutions.slice();
  },
  onDidStartTask: onDidStartTaskEmitter.event,
  onDidEndTask: onDidEndTaskEmitter.event,
  onDidStartTaskProcess: onDidStartTaskProcessEmitter.event,
  onDidEndTaskProcess: onDidEndTaskProcessEmitter.event,
};

class TabInputText {
  constructor(uri) {
    this.uri = uri;
  }
}

class TabInputTextDiff {
  constructor(original, modified) {
    this.original = original;
    this.modified = modified;
  }
}

class TabInputCustom {
  constructor(uri, viewType) {
    this.uri = uri;
    this.viewType = viewType === undefined || viewType === null ? '' : String(viewType);
  }
}

class TabInputWebview {
  constructor(viewType) {
    this.viewType = viewType === undefined || viewType === null ? '' : String(viewType);
  }
}

class TabInputNotebook {
  constructor(uri, notebookType) {
    this.uri = uri;
    this.notebookType = notebookType === undefined || notebookType === null ? '' : String(notebookType);
  }
}

class TabInputNotebookDiff {
  constructor(original, modified, notebookType) {
    this.original = original;
    this.modified = modified;
    this.notebookType = notebookType === undefined || notebookType === null ? '' : String(notebookType);
  }
}

class TabInputTerminal {}

class TabInputInteractiveWindow {
  constructor(uri) {
    this.uri = uri;
  }
}

class TabInputTextMerge {
  constructor(base, input1, input2) {
    this.base = base;
    this.input1 = input1;
    this.input2 = input2;
  }
}

class TabInputTextMultiDiff {
  constructor(textDiffs) {
    this.textDiffs = Array.isArray(textDiffs) ? textDiffs : [];
  }
}

const EMPTY_TAB_GROUP_TABS = Object.freeze([]);
const EMPTY_TAB_GROUP = Object.freeze({
  isActive: true,
  viewColumn: 1,
  activeTab: undefined,
  tabs: EMPTY_TAB_GROUP_TABS,
});
const onDidChangeTabGroupsEmitter = new EventEmitter();
const onDidChangeTabsEmitter = new EventEmitter();
const onDidChangeActiveNotebookEditorEmitter = new EventEmitter();
const onDidChangeVisibleNotebookEditorsEmitter = new EventEmitter();
const onDidChangeNotebookEditorSelectionEmitter = new EventEmitter();
const onDidChangeNotebookEditorVisibleRangesEmitter = new EventEmitter();
const portAttributesProviders = new Map();
const windowTabGroups = {
  get all() {
    return Object.freeze([]);
  },
  get activeTabGroup() {
    return EMPTY_TAB_GROUP;
  },
  onDidChangeTabGroups: onDidChangeTabGroupsEmitter.event,
  onDidChangeTabs: onDidChangeTabsEmitter.event,
  close(_tabOrGroup, _preserveFocus) {
    return Promise.resolve(true);
  },
};

const window = {
  get activeTextEditor() {
    return activeEditor();
  },
  get activeTerminal() {
    return activeTerminal;
  },
  get terminals() {
    return terminals.slice();
  },
  get visibleTextEditors() {
    const editor = activeEditor();
    return editor ? [editor] : [];
  },
  get state() {
    return { ...currentWindowState };
  },
  get activeColorTheme() {
    return { kind: activeColorThemeKind };
  },
  get tabGroups() {
    return windowTabGroups;
  },
  activeNotebookEditor: undefined,
  get visibleNotebookEditors() {
    return [];
  },
  onDidChangeActiveNotebookEditor: onDidChangeActiveNotebookEditorEmitter.event,
  onDidChangeVisibleNotebookEditors: onDidChangeVisibleNotebookEditorsEmitter.event,
  onDidChangeNotebookEditorSelection: onDidChangeNotebookEditorSelectionEmitter.event,
  onDidChangeNotebookEditorVisibleRanges: onDidChangeNotebookEditorVisibleRangesEmitter.event,
  showNotebookDocument(_notebook, _options) {
    const emitter = new EventEmitter();
    const editor = {
      notebook: _notebook,
      selections: [],
      visibleRanges: [],
      viewColumn: 1,
      onDidChangeSelection: emitter.event,
      revealRange() {},
    };
    return Promise.resolve(editor);
  },
  createQuickPick() {
    return createQuickPickImpl();
  },
  createInputBox() {
    return createInputBoxImpl();
  },
  showInformationMessage(message, ...items) {
    return messageActionRequest('info', message, items);
  },
  showWarningMessage(message, ...items) {
    return messageActionRequest('warning', message, items);
  },
  showErrorMessage(message, ...items) {
    return messageActionRequest('error', message, items);
  },
  showQuickPick(items, options, token) {
    return showQuickPickImpl(items, options, token);
  },
  showInputBox(options, token) {
    return showInputBoxImpl(options, token);
  },
  showOpenDialog(options, token) {
    return showOpenDialogImpl(options, token);
  },
  showSaveDialog(options, token) {
    return showSaveDialogImpl(options, token);
  },
  errorMessage(message, ...items) {
    return messageActionRequest('error', message, items);
  },
  registerShareProvider(_provider) {
    return noopDisposable();
  },
  registerQuickDiffProvider(_schemeOrOptions, _provider) {
    return noopDisposable();
  },
  showWorkspaceFolderPick(options, token) {
    const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
    if (!root) return Promise.resolve(undefined);
    const folder = {
      uri: Uri.file(root),
      name: nodePath.basename(root) || root,
      index: 0,
    };
    const items = [{ label: folder.name, description: root, detail: '', folder }];
    return showQuickPickImpl(
      items,
      options && typeof options === 'object' ? options : {},
      token
    ).then((selected) => (selected && selected.folder ? selected.folder : undefined));
  },
  showTextDocument(documentOrUri, columnOrOptions, preserveFocusArg) {
    const path = pathOfUriOrPath(documentOrUri);
    if (!path) return Promise.reject(new Error('cannot show document: no path'));
    let options = {};
    if (typeof columnOrOptions === 'number') {
      options = { viewColumn: columnOrOptions, preserveFocus: !!preserveFocusArg };
    } else if (columnOrOptions && typeof columnOrOptions === 'object') {
      options = columnOrOptions;
    }
    const selection = serializeSelection(options.selection);
    const showOptions = {
      selection,
      preserveFocus: !!options.preserveFocus,
      preview: options.preview,
    };
    const request =
      typeof bridge.showDocument === 'function'
        ? Promise.resolve(bridge.showDocument(path, showOptions))
        : Promise.resolve(false);
    return request.then((ok) => {
      if (ok === false) throw new Error(`cannot show document: ${path}`);
      const normalize = (value) => String(value).replace(/\\/g, '/');
      const editor = activeEditor();
      if (
        editor &&
        editor.document &&
        normalize(editor.document.fileName) === normalize(path)
      ) {
        return editor;
      }
      if (documentOrUri instanceof TextDocument) {
        const fallback = new TextEditor(documentOrUri, { selection });
        return fallback;
      }
      const snapshot = bridge.getDocument ? bridge.getDocument(path) : undefined;
      const doc = snapshot ? documentFromSnapshot(snapshot) : undefined;
      if (doc) return new TextEditor(doc, { selection });
      throw new Error(`cannot show document: ${path}`);
    });
  },
  createStatusBarItem,
  createChatStatusItem(id) {
    return createChatStatusItemImpl(id);
  },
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
  registerUriHandler(provider) {
    return registerUriHandler(provider);
  },
  registerWebviewViewProvider(viewId, provider, options) {
    return registerWebviewViewProvider(viewId, provider, options);
  },
  registerWebviewPanelSerializer(viewType, serializer) {
    return registerWebviewPanelSerializer(viewType, serializer);
  },
  registerCustomEditorProvider(viewType, provider, options) {
    return registerCustomEditorProviderImpl(viewType, provider, options);
  },
  registerTreeDataProvider(viewId, provider) {
    return registerTreeDataProvider(viewId, provider);
  },
  createTreeView(viewId, options) {
    return createTreeView(viewId, options);
  },
  createWebviewPanel(viewType, title, showOptions, options) {
    return createWebviewPanelApi(viewType, title, showOptions, options);
  },
  createTerminal(optionsOrName, shellPath, shellArgs) {
    let options;
    if (typeof optionsOrName === 'string' && shellPath !== undefined) {
      options = { name: optionsOrName, shellPath, shellArgs };
    } else if (typeof optionsOrName === 'string') {
      options = { name: optionsOrName };
    } else {
      options = optionsOrName && typeof optionsOrName === 'object' ? optionsOrName : {};
    }
    return new Terminal(options);
  },
  registerTerminalProfileProvider(id, provider) {
    return registerTerminalProfileProviderImpl(id, provider);
  },
  registerTerminalLinkProvider(_provider) {
    return noopDisposable();
  },
  registerTerminalQuickFixProvider(_id, _provider) {
    return noopDisposable();
  },
  registerExternalUriOpener(_id, _opener, _metadata) {
    return noopDisposable();
  },
  registerFileDecorationProvider(_provider) {
    return noopDisposable();
  },
  withProgress(options, task) {
    const opts = options && typeof options === 'object' ? options : {};
    const requestId = bridge.nextId();
    const source = new CancellationTokenSource();
    progressSources.set(requestId, source);
    const location =
      opts.location === 1 ? 'scm' : opts.location === 15 ? 'notification' : 'window';
    bridge.send({
      type: 'progressStart',
      requestId,
      title: typeof opts.title === 'string' ? opts.title : '',
      location,
      cancellable: !!opts.cancellable,
    });
    const progress = {
      report(value) {
        if (!value || typeof value !== 'object') return;
        const message = typeof value.message === 'string' ? value.message : '';
        let numeric;
        if (typeof value.increment === 'number') numeric = value.increment;
        else if (typeof value.value === 'number') numeric = value.value;
        const update = { type: 'progressUpdate', requestId, message };
        if (numeric !== undefined) update.value = numeric;
        bridge.send(update);
      },
    };
    return Promise.resolve()
      .then(() => task(progress, source.token))
      .finally(() => {
        progressSources.delete(requestId);
        try {
          source.dispose();
        } catch (_err) {
          // ignore
        }
        bridge.send({ type: 'progressEnd', requestId });
      });
  },
  withScmProgress(task) {
    return Promise.resolve().then(() => task({ report() {} }));
  },
  onDidChangeActiveTextEditor: onDidChangeActiveTextEditorEmitter.event,
  onDidChangeTextEditorSelection: onDidChangeTextEditorSelectionEmitter.event,
  onDidChangeTextEditorVisibleRanges: onDidChangeTextEditorVisibleRangesEmitter.event,
  onDidChangeTextEditorOptions: onDidChangeTextEditorOptionsEmitter.event,
  onDidChangeTextEditorViewColumn: onDidChangeTextEditorViewColumnEmitter.event,
  onDidChangeVisibleTextEditors: onDidChangeVisibleTextEditorsEmitter.event,
  onDidChangeActiveColorTheme: onDidChangeActiveColorThemeEmitter.event,
  onDidChangeWindowState: onDidChangeWindowStateEmitter.event,
  onDidOpenTerminal: onDidOpenTerminalEmitter.event,
  onDidCloseTerminal: onDidCloseTerminalEmitter.event,
  onDidChangeActiveTerminal: onDidChangeActiveTerminalEmitter.event,
  onDidChangeTerminalState: onDidChangeTerminalStateEmitter.event,
  onDidStartTerminalShellExecution: onDidStartTerminalShellExecutionEmitter.event,
  onDidEndTerminalShellExecution: onDidEndTerminalShellExecutionEmitter.event,
  onDidChangeTerminalShellIntegration: onDidChangeTerminalShellIntegrationEmitter.event,
  onDidWriteTerminalData: onDidWriteTerminalDataEmitter.event,
  onDidExecuteTerminalCommand: onDidExecuteTerminalCommandEmitter.event,
};

const chatStatusItems = new Map();

function createChatStatusItemImpl(id) {
  const key = String(id === undefined || id === null ? '' : id).trim();
  if (!key) throw new Error('createChatStatusItem requires a non-empty id');
  if (chatStatusItems.has(key)) throw new Error(`Chat status item '${key}' already exists`);
  const item = {
    id: key,
    _title: undefined,
    _description: undefined,
    _detail: undefined,
    _visible: false,
    get title() {
      return this._title;
    },
    set title(value) {
      this._title = value;
    },
    get description() {
      return this._description;
    },
    set description(value) {
      this._description = value;
    },
    get detail() {
      return this._detail;
    },
    set detail(value) {
      this._detail = value;
    },
    show() {
      this._visible = true;
    },
    hide() {
      this._visible = false;
    },
    dispose() {
      this._visible = false;
      if (chatStatusItems.get(key) === this) chatStatusItems.delete(key);
    },
  };
  chatStatusItems.set(key, item);
  return item;
}

// ---------------------------------------------------------------------------
// Virtual documents and custom file system providers
// ---------------------------------------------------------------------------

const textDocumentContentProviders = new Map(); // scheme -> entry
const fileSystemProviders = new Map(); // scheme -> entry
const virtualDocuments = new Map(); // uri string -> snapshot
let nextUntitledDocumentId = 1;

function openNonFileDocument(uri) {
  const key = uri.toString();
  const prev = virtualDocuments.get(key);
  if (prev) return documentFromSnapshot(prev) || new TextDocument(prev);
  const path =
    uri.scheme === 'untitled' ? key : uri.path || uri.toString();
  const snapshot = {
    path,
    uri: uri.toJSON(),
    languageId: languageIdForPath(uri.path || path),
    version: 1,
    text: '',
  };
  virtualDocuments.set(key, snapshot);
  return documentFromSnapshot(snapshot) || new TextDocument(snapshot);
}

function uriFromUnknown(value) {
  if (value instanceof Uri) return value;
  if (typeof value === 'string') return Uri.parse(value);
  if (value && typeof value === 'object') {
    if (typeof value.scheme === 'string' && typeof value.path === 'string') {
      return new Uri(
        value.scheme,
        typeof value.authority === 'string' ? value.authority : '',
        value.path,
        typeof value.query === 'string' ? value.query : '',
        typeof value.fragment === 'string' ? value.fragment : ''
      );
    }
    if (typeof value.fsPath === 'string') return Uri.file(value.fsPath);
    if (typeof value.path === 'string') return Uri.file(value.path);
  }
  return undefined;
}

function providerForUri(method, uri) {
  if (!uri || uri.scheme === 'file') return undefined;
  const entry = fileSystemProviders.get(uri.scheme);
  if (!entry) return undefined;
  const provider = entry.provider || {};
  if (typeof provider[method] !== 'function') return undefined;
  return provider;
}

function virtualDocumentSnapshot(uri) {
  const key = uri.toString();
  const prev = virtualDocuments.get(key);
  const path = uri.path || key;
  const snapshot = {
    path,
    uri: uri.toJSON(),
    languageId: prev ? prev.languageId : languageIdForPath(path),
    version: prev ? prev.version : 1,
    text: prev ? prev.text : '',
  };
  virtualDocuments.set(key, snapshot);
  return snapshot;
}

async function fetchVirtualText(entry, uri) {
  const source = new CancellationTokenSource();
  try {
    const text = await Promise.resolve(entry.provider.provideTextDocumentContent(uri, source.token));
    return text === undefined || text === null ? '' : String(text);
  } finally {
    try {
      source.dispose();
    } catch (_err) {
      // ignore
    }
  }
}

async function openVirtualDocument(uri, useFileSystem) {
  const key = uri.toString();
  const prev = virtualDocuments.get(key);
  const entry = textDocumentContentProviders.get(uri.scheme);
  let text = prev ? prev.text : '';
  if (!useFileSystem && entry) {
    text = await fetchVirtualText(entry, uri);
  } else if (useFileSystem) {
    const provider = providerForUri('readFile', uri);
    if (provider) {
      const bytes = await Promise.resolve(provider.readFile(uri));
      text = bytes === undefined || bytes === null ? '' : Buffer.from(bytes).toString('utf8');
    }
  }
  const changed = !prev || prev.text !== text;
  const snapshot = virtualDocumentSnapshot(uri);
  if (changed) {
    snapshot.text = text;
    if (prev) snapshot.version = prev.version + 1;
    virtualDocuments.set(key, snapshot);
  }
  return documentFromSnapshot(snapshot) || new TextDocument(snapshot);
}

async function refreshVirtualDocument(uri) {
  const key = uri.toString();
  const entry = textDocumentContentProviders.get(uri.scheme);
  if (!entry) return;
  const prev = virtualDocuments.get(key);
  if (!prev) return;
  const text = await fetchVirtualText(entry, uri);
  if (prev.text === text) return;
  const snapshot = virtualDocumentSnapshot(uri);
  const previousText = snapshot.text;
  snapshot.text = text;
  snapshot.version = prev.version + 1;
  virtualDocuments.set(key, snapshot);
  const doc = documentFromSnapshot(snapshot) || new TextDocument(snapshot);
  onDidChangeTextDocumentEmitter.fire({
    document: doc,
    contentChanges: diffTextContentChanges(previousText, text),
    reason: undefined,
  });
}

function registerTextDocumentContentProvider(scheme, provider) {
  const key = String(scheme === undefined || scheme === null ? '' : scheme);
  if (!key) throw new Error('Text document content provider scheme must be non-empty');
  if (!provider || typeof provider !== 'object') {
    throw new Error('Text document content provider must be an object');
  }
  const previous = textDocumentContentProviders.get(key);
  if (previous && previous.changeSub && typeof previous.changeSub.dispose === 'function') {
    const oldSub = previous.changeSub;
    previous.changeSub = undefined;
    try {
      oldSub.dispose();
    } catch (_err) {
      // ignore disposal failures from a superseded provider
    }
  }
  const entry = { provider, changeSub: undefined };
  textDocumentContentProviders.set(key, entry);
  if (typeof provider.onDidChange === 'function') {
    try {
      entry.changeSub = provider.onDidChange((uri) => {
        if (uri === undefined || uri === null) {
          for (const docKey of Array.from(virtualDocuments.keys())) {
            const parsed = Uri.parse(docKey);
            if (parsed.scheme === key) {
              refreshVirtualDocument(parsed).catch((err) =>
                bridge.log(`content provider refresh failed: ${err && err.stack ? err.stack : err}`)
              );
            }
          }
          return;
        }
        const target = uriFromUnknown(uri);
        if (target && target.scheme === key) {
          refreshVirtualDocument(target).catch((err) =>
            bridge.log(`content provider refresh failed: ${err && err.stack ? err.stack : err}`)
          );
        }
      });
    } catch (_err) {
      entry.changeSub = undefined;
    }
  }
  return new Disposable(() => {
    if (textDocumentContentProviders.get(key) === entry) {
      textDocumentContentProviders.delete(key);
    }
    if (entry.changeSub && typeof entry.changeSub.dispose === 'function') {
      const sub = entry.changeSub;
      entry.changeSub = undefined;
      try {
        sub.dispose();
      } catch (_err) {
        // ignore
      }
    }
  });
}

function registerFileSystemProvider(scheme, provider, options) {
  const key = String(scheme === undefined || scheme === null ? '' : scheme);
  if (!key) throw new Error('File system provider scheme must be non-empty');
  if (!provider || typeof provider !== 'object') {
    throw new Error('File system provider must be an object');
  }
  const entry = { provider, options: options && typeof options === 'object' ? options : {} };
  fileSystemProviders.set(key, entry);
  return new Disposable(() => {
    if (fileSystemProviders.get(key) === entry) fileSystemProviders.delete(key);
  });
}

const fileSystemWatchers = new Map();

function createFileSystemWatcher(
  globPattern,
  ignoreCreateEvents,
  ignoreChangeEvents,
  ignoreDeleteEvents
) {
  const id = Number(
    typeof bridge.registerFileSystemWatcher === 'function'
      ? bridge.registerFileSystemWatcher(
          globPattern,
          Boolean(ignoreCreateEvents),
          Boolean(ignoreChangeEvents),
          Boolean(ignoreDeleteEvents)
        )
      : 0
  );
  const createEmitter = new EventEmitter();
  const changeEmitter = new EventEmitter();
  const deleteEmitter = new EventEmitter();
  const entry = { create: createEmitter, change: changeEmitter, remove: deleteEmitter };
  if (id) fileSystemWatchers.set(id, entry);
  let disposed = false;
  return {
    onDidCreate: createEmitter.event,
    onDidChange: changeEmitter.event,
    onDidDelete: deleteEmitter.event,
    dispose() {
      if (disposed) return;
      disposed = true;
      if (id) fileSystemWatchers.delete(id);
      createEmitter.dispose();
      changeEmitter.dispose();
      deleteEmitter.dispose();
      if (id && typeof bridge.unregisterFileSystemWatcher === 'function') {
        bridge.unregisterFileSystemWatcher(id);
      }
    },
  };
}

function fireFileSystemWatcherEvent(id, kind, pathValue) {
  const entry = fileSystemWatchers.get(Number(id));
  if (!entry) return;
  const pathText = pathValue === undefined || pathValue === null ? '' : String(pathValue);
  const uri = Uri.file(pathText);
  try {
    if (kind === 'create') entry.create.fire(uri);
    else if (kind === 'change') entry.change.fire(uri);
    else if (kind === 'delete') entry.remove.fire(uri);
  } catch (err) {
    bridge.log(`file watcher listener failed: ${err && err.stack ? err.stack : err}`);
  }
}

const directTaskProviders = new Map(); // type -> [{ type, provider, token }]
const activeTaskExecutions = [];
let directTaskExecutionCounter = 1;
function taskTypeOf(task) {
  return task && task.definition && typeof task.definition.type === 'string'
    ? task.definition.type
    : undefined;
}

const SHELL_UNSAFE_CHARS = /[\s"'`$\\|&;<>()*?[\]{}!#~]/;
const SHELL_SAFE_WORD = /^[A-Za-z0-9_@%+=:,./-]+$/;

function shellStrongQuote(text, quote) {
  const q = quote || "'";
  if (q === "'") {
    // POSIX single-quote escaping: close quote, escape a literal quote, reopen.
    return `'${text.replace(/'/g, "'\\''")}'`;
  }
  const escaped = text.split('\\').join('\\\\').split(q).join('\\' + q);
  return `${q}${escaped}${q}`;
}

function shellWeakQuote(text, quote) {
  const q = quote || '"';
  if (q === '"') {
    const escaped = text.replace(/[\\"$`]/g, '\\$&');
    return `"${escaped}"`;
  }
  const escaped = text.split('\\').join('\\\\').split(q).join('\\' + q);
  return `${q}${escaped}${q}`;
}

function shellEscapeArg(text, escapeOption) {
  if (escapeOption && typeof escapeOption === 'object') {
    const chars = String(escapeOption.charsToEscape || '');
    const esc =
      typeof escapeOption.escapeChar === 'string'
        ? escapeOption.escapeChar
        : typeof escapeOption.escapeCharacter === 'string'
          ? escapeOption.escapeCharacter
          : '\\';
    return Array.from(text)
      .map((ch) => (chars.includes(ch) ? esc + ch : ch))
      .join('');
  }
  const esc = typeof escapeOption === 'string' && escapeOption ? escapeOption : '\\';
  return Array.from(text)
    .map((ch) => (SHELL_UNSAFE_CHARS.test(ch) ? esc + ch : ch))
    .join('');
}

function taskShellQuote(value, shellQuoting) {
  const text =
    value && typeof value === 'object' && value.value !== undefined && value.value !== null
      ? String(value.value)
      : String(value === undefined || value === null ? '' : value);
  const mode =
    value && typeof value === 'object' && typeof value.quoting === 'number'
      ? value.quoting
      : undefined;
  const opts = shellQuoting && typeof shellQuoting === 'object' ? shellQuoting : {};
  if (mode === ShellQuoting.Strong) {
    const strong = typeof opts.strong === 'string' ? opts.strong : undefined;
    return shellStrongQuote(text, strong);
  }
  if (mode === ShellQuoting.Weak) {
    const weak = typeof opts.weak === 'string' ? opts.weak : undefined;
    return shellWeakQuote(text, weak);
  }
  if (mode === ShellQuoting.Escape) {
    return shellEscapeArg(text, opts.escape);
  }
  if (SHELL_SAFE_WORD.test(text)) return text;
  const strong = typeof opts.strong === 'string' ? opts.strong : undefined;
  return shellStrongQuote(text, strong);
}

function shellExecutionCommandLine(execution) {
  if (typeof execution.commandLine === 'string') return execution.commandLine;
  if (execution.command === undefined || execution.command === null) return '';
  const opts = execution.options && typeof execution.options === 'object' ? execution.options : {};
  const command = taskShellQuote(execution.command, opts.shellQuoting);
  const args = Array.isArray(execution.args)
    ? execution.args.map((arg) => taskShellQuote(arg, opts.shellQuoting))
    : [];
  if (!command && args.length === 0) return '';
  const parts = command ? [command, ...args] : args;
  return parts.join(' ');
}

function taskOptionsCwd(options) {
  if (!options || typeof options !== 'object') return undefined;
  if (!options.cwd) return undefined;
  return pathOfUriOrPath(options.cwd);
}

function taskOptionsEnv(options) {
  const env = {};
  if (options && typeof options === 'object' && options.env && typeof options.env === 'object') {
    for (const [key, value] of Object.entries(options.env)) {
      if (value !== undefined && value !== null) env[key] = String(value);
    }
  }
  return env;
}

function registerTaskProviderImpl(type, provider) {
  const key = String(type === undefined || type === null ? '' : type);
  if (!key) throw new Error('registerTaskProvider requires a task type');
  if (!provider || typeof provider !== 'object' || typeof provider.provideTasks !== 'function') {
    throw new Error('registerTaskProvider requires a provider with provideTasks');
  }
  const entry = { type: key, provider, token: {} };
  const list = directTaskProviders.get(key) || [];
  list.push(entry);
  directTaskProviders.set(key, list);
  return new Disposable(() => {
    const current = directTaskProviders.get(key);
    if (!current) return;
    const next = current.filter((item) => item.token !== entry.token);
    if (next.length > 0) directTaskProviders.set(key, next);
    else directTaskProviders.delete(key);
  });
}

async function fetchTasksImpl(filter) {
  const opts = filter && typeof filter === 'object' ? filter : {};
  const typeFilter = typeof opts.type === 'string' && opts.type ? opts.type : undefined;
  if (typeof bridge.activateTaskProviders === 'function') {
    try {
      await Promise.resolve(bridge.activateTaskProviders(typeFilter));
    } catch (err) {
      try {
        bridge.log(`task provider activation failed: ${err && err.stack ? err.stack : err}`);
      } catch (_err) {
        // ignore
      }
    }
  }
  const tasks = [];
  for (const [type, entries] of directTaskProviders) {
    if (typeFilter && type !== typeFilter) continue;
    for (const entry of entries) {
      const source = new CancellationTokenSource();
      try {
        const provided = await Promise.resolve(
          entry.provider.provideTasks(source.token)
        );
        if (!Array.isArray(provided)) continue;
        for (const task of provided) {
          if (!task || typeof task !== 'object') continue;
          if (typeFilter && taskTypeOf(task) !== typeFilter) continue;
          tasks.push(task);
        }
      } catch (err) {
        try {
          bridge.log(`task provider '${type}' failed: ${err && err.stack ? err.stack : err}`);
        } catch (_err) {
          // ignore
        }
      } finally {
        try {
          source.dispose();
        } catch (_err) {
          // ignore
        }
      }
    }
  }
  return tasks;
}

async function executeTaskImpl(task) {
  if (!task || typeof task !== 'object') {
    throw new Error('executeTask requires a Task');
  }
  let resolved = task;
  if (!resolved.execution) {
    const type = taskTypeOf(resolved);
    const entries = type ? directTaskProviders.get(type) || [] : [];
    for (const entry of entries) {
      if (!entry.provider || typeof entry.provider.resolveTask !== 'function') continue;
      const source = new CancellationTokenSource();
      try {
        const candidate = await Promise.resolve(entry.provider.resolveTask(resolved, source.token));
        if (candidate && typeof candidate === 'object') {
          resolved = candidate;
        }
      } finally {
        try {
          source.dispose();
        } catch (_err) {
          // ignore
        }
      }
      if (resolved && resolved.execution) break;
    }
  }
  const execution = resolved && resolved.execution;
  if (!execution || typeof execution !== 'object') {
    throw new Error('Task has no execution');
  }
  let terminal;
  let ended = false;
  let executionId = 0;
  const finishTask = (disposeTerminal, exitCode) => {
    if (ended) return;
    ended = true;
    const idx = activeTaskExecutions.indexOf(taskExecution);
    if (idx >= 0) activeTaskExecutions.splice(idx, 1);
    if (disposeTerminal !== false && terminal) {
      try {
        terminal.dispose();
      } catch (_err) {
        // ignore
      }
    }
    try {
      onDidEndTaskEmitter.fire({ execution: taskExecution });
    } catch (_err) {
      // ignore
    }
    try {
      onDidEndTaskProcessEmitter.fire({
        execution: taskExecution,
        exitCode: typeof exitCode === 'number' ? exitCode : undefined,
      });
    } catch (_err) {
      // ignore
    }
  };
  const taskExecution = {
    task: resolved,
    terminate() {
      finishTask(true, undefined);
    },
  };
  const taskName =
    typeof resolved.name === 'string' && resolved.name
      ? resolved.name
      : typeof resolved.source === 'string' && resolved.source
        ? resolved.source
        : 'task';
  if (execution instanceof ShellExecution || typeof execution.commandLine === 'string') {
    const opts = execution.options && typeof execution.options === 'object' ? execution.options : {};
    const terminalOptions = {
      name: taskName,
      cwd: taskOptionsCwd(opts),
      env: taskOptionsEnv(opts),
    };
    if (typeof opts.executable === 'string' && opts.executable) {
      terminalOptions.shellPath = opts.executable;
    }
    if (Array.isArray(opts.shellArgs) && opts.shellArgs.length > 0) {
      terminalOptions.shellArgs = opts.shellArgs.map(String);
    }
    terminal = window.createTerminal(terminalOptions);
    terminal.show();
    const commandLine = shellExecutionCommandLine(execution);
    if (commandLine) terminal.sendText(commandLine, true);
  } else if (
    execution instanceof ProcessExecution ||
    (typeof execution.process === 'string' && Array.isArray(execution.args))
  ) {
    const opts = execution.options && typeof execution.options === 'object' ? execution.options : {};
    terminal = window.createTerminal({
      name: taskName,
      shellPath: String(execution.process),
      shellArgs: Array.isArray(execution.args) ? execution.args.map(String) : [],
      cwd: taskOptionsCwd(opts),
      env: taskOptionsEnv(opts),
    });
    terminal.show();
  } else if (execution instanceof CustomExecution) {
    if (typeof execution.callback !== 'function') {
      throw new Error('CustomExecution requires a callback returning a pseudoterminal');
    }
    const pty = await Promise.resolve(
      execution.callback(resolved.definition || {})
    );
    if (!pty || typeof pty !== 'object' || typeof pty.open !== 'function') {
      throw new Error('CustomExecution callback must return a Pseudoterminal');
    }
    terminal = window.createTerminal({ name: taskName, pty });
    terminal.show();
    terminal.onDidClose(() => {
      const exitCode =
        terminal && terminal.exitStatus && typeof terminal.exitStatus.code === 'number'
          ? terminal.exitStatus.code
          : undefined;
      finishTask(false, exitCode);
    });
  } else {
    throw new Error('Task execution type is not supported');
  }
  activeTaskExecutions.push(taskExecution);
  executionId = directTaskExecutionCounter++;
  try {
    onDidStartTaskEmitter.fire({ execution: taskExecution });
  } catch (_err) {
    // ignore
  }
  try {
    onDidStartTaskProcessEmitter.fire({
      execution: taskExecution,
      processId: terminal && typeof terminal._id === 'number' ? terminal._id : executionId,
    });
  } catch (_err) {
    // ignore
  }
  return taskExecution;
}

const directTasks = {
  registerTaskProvider(type, provider) {
    return registerTaskProviderImpl(type, provider);
  },
  fetchTasks(filter) {
    return fetchTasksImpl(filter);
  },
  executeTask(task) {
    return executeTaskImpl(task);
  },
  get taskExecutions() {
    return activeTaskExecutions.slice();
  },
  onDidStartTask: onDidStartTaskEmitter.event,
  onDidEndTask: onDidEndTaskEmitter.event,
  onDidStartTaskProcess: onDidStartTaskProcessEmitter.event,
  onDidEndTaskProcess: onDidEndTaskProcessEmitter.event,
};

function isWorkbenchMode() {
  return typeof bridge.isWorkbench === 'function' && bridge.isWorkbench() === true;
}

const tasks = {
  registerTaskProvider(type, provider) {
    return isWorkbenchMode()
      ? bridgeTasks.registerTaskProvider(type, provider)
      : directTasks.registerTaskProvider(type, provider);
  },
  fetchTasks(filter) {
    return isWorkbenchMode()
      ? bridgeTasks.fetchTasks(filter)
      : directTasks.fetchTasks(filter);
  },
  executeTask(task) {
    return isWorkbenchMode()
      ? bridgeTasks.executeTask(task)
      : directTasks.executeTask(task);
  },
  get taskExecutions() {
    return isWorkbenchMode()
      ? bridgeTasks.taskExecutions
      : directTasks.taskExecutions;
  },
  onDidStartTask: onDidStartTaskEmitter.event,
  onDidEndTask: onDidEndTaskEmitter.event,
  onDidStartTaskProcess: onDidStartTaskProcessEmitter.event,
  onDidEndTaskProcess: onDidEndTaskProcessEmitter.event,
};

const terminalProfileProviders = new Map(); // id -> { provider, token }

function registerTerminalProfileProviderImpl(id, provider) {
  const key = String(id === undefined || id === null ? '' : id);
  if (!key) throw new Error('registerTerminalProfileProvider requires a profile id');
  if (!provider || typeof provider !== 'object' || typeof provider.provideTerminalProfile !== 'function') {
    throw new Error('registerTerminalProfileProvider requires a provider with provideTerminalProfile');
  }
  const entry = { provider, token: {} };
  terminalProfileProviders.set(key, entry);
  if (typeof bridge.registerTerminalProfileProvider === 'function') {
    bridge.registerTerminalProfileProvider(key, entry.token);
  }
  return new Disposable(() => {
    const current = terminalProfileProviders.get(key);
    if (current && current.token === entry.token) terminalProfileProviders.delete(key);
    if (typeof bridge.unregisterTerminalProfileProvider === 'function') {
      bridge.unregisterTerminalProfileProvider(key, entry.token);
    }
  });
}

async function launchTerminalProfileImpl(id) {
  const key = String(id === undefined || id === null ? '' : id);
  const entry = terminalProfileProviders.get(key);
  if (!entry || !entry.provider || typeof entry.provider.provideTerminalProfile !== 'function') {
    return false;
  }
  const source = new CancellationTokenSource();
  try {
    const profile = await Promise.resolve(entry.provider.provideTerminalProfile(source.token));
    const options =
      profile && typeof profile === 'object' && profile.options ? profile.options : profile;
    if (!options || typeof options !== 'object') return false;
    const terminal = window.createTerminal(options);
    terminal.show();
    return true;
  } catch (err) {
    try {
      bridge.log(`terminal profile '${key}' failed: ${err && err.stack ? err.stack : err}`);
    } catch (_err) {
      // ignore
    }
    return false;
  } finally {
    try {
      source.dispose();
    } catch (_err) {
      // ignore
    }
  }
}

const notebookSerializers = new Map();
const aiTextSearchProviders = new Map();
const notebookCellStatusBarProviders = new Map();
let nextNotebookSerializerToken = 1;
const notebookDocumentsByUri = new Map();
const onDidOpenNotebookDocumentEmitter = new EventEmitter();
const onDidChangeNotebookDocumentEmitter = new EventEmitter();
const onDidSaveNotebookDocumentEmitter = new EventEmitter();
const onDidCloseNotebookDocumentEmitter = new EventEmitter();
const resourceLabelFormatters = new Map();
const remoteAuthorityResolvers = new Map();
let nextUntitledNotebookId = 1;

function registerNotebookSerializerImpl(notebookType, serializer, options) {
  const token = nextNotebookSerializerToken++;
  notebookSerializers.set(notebookType, { serializer, options, token });
  return new Disposable(() => {
    const current = notebookSerializers.get(notebookType);
    if (current && current.token === token) notebookSerializers.delete(notebookType);
  });
}

const workspace = {
  isTrusted: true,
  onDidGrantWorkspaceTrust: new EventEmitter().event,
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
  get notebookDocuments() {
    return Array.from(notebookDocumentsByUri.values()).filter((doc) => !doc.isClosed);
  },
  onDidOpenNotebookDocument: onDidOpenNotebookDocumentEmitter.event,
  onDidChangeNotebookDocument: onDidChangeNotebookDocumentEmitter.event,
  onDidSaveNotebookDocument: onDidSaveNotebookDocumentEmitter.event,
  onDidCloseNotebookDocument: onDidCloseNotebookDocumentEmitter.event,
  get isAgentManaged() {
    return typeof bridge.isAgentManaged === 'function' ? Boolean(bridge.isAgentManaged()) : false;
  },
  isResourceTrusted(_uri) {
    return Promise.resolve(Boolean(workspace.isTrusted));
  },
  requestResourceTrust(_options) {
    return Promise.resolve(Boolean(workspace.isTrusted));
  },
  onDidChangeWorkspaceTrustedFolders: onDidChangeWorkspaceTrustedFoldersEmitter.event,
  get textDocuments() {
    const snapshots = (bridge.getDocuments ? bridge.getDocuments() : []) || [];
    const docs = snapshots.map((snapshot) => documentFromSnapshot(snapshot)).filter(Boolean);
    const seen = new Set(snapshots.map((snapshot) => documentSnapshotBase(snapshot)));
    for (const snapshot of virtualDocuments.values()) {
      const base = documentSnapshotBase(snapshot);
      if (seen.has(base)) continue;
      const doc = documentFromSnapshot(snapshot);
      if (doc) docs.push(doc);
    }
    return docs;
  },
  getConfiguration,
  openTextDocument(uriOrPathOrOptions) {
    let path;
    let languageId = 'plaintext';
    if (typeof uriOrPathOrOptions === 'string') {
      if (looksLikeUriString(uriOrPathOrOptions)) {
        const parsed = Uri.parse(uriOrPathOrOptions);
        if (parsed.scheme === 'file') {
          path = parsed.path || uriOrPathOrOptions;
        } else if (
          textDocumentContentProviders.has(parsed.scheme) ||
          fileSystemProviders.has(parsed.scheme)
        ) {
          const useFs = !textDocumentContentProviders.has(parsed.scheme);
          return openVirtualDocument(parsed, useFs);
        } else {
          return Promise.resolve(openNonFileDocument(parsed));
        }
      } else {
        path = uriOrPathOrOptions;
      }
    } else if (uriOrPathOrOptions && typeof uriOrPathOrOptions === 'object') {
      if (Object.prototype.hasOwnProperty.call(uriOrPathOrOptions, 'language') && typeof uriOrPathOrOptions.content === 'string') {
        path = `untitled:Untitled-${nextUntitledDocumentId++}`;
        languageId = uriOrPathOrOptions.language || 'plaintext';
        const uri = Uri.parse(path);
        const snapshot = {
          path,
          uri: uri.toJSON(),
          languageId,
          text: uriOrPathOrOptions.content,
          version: 1,
          isDirty: uriOrPathOrOptions.content.length > 0,
        };
        virtualDocuments.set(uri.toString(), snapshot);
        return Promise.resolve(
          documentFromSnapshot(snapshot) || new TextDocument(snapshot)
        );
      }
      const uri = uriFromUnknown(uriOrPathOrOptions);
      if (uri && uri.scheme !== 'file') {
        if (
          textDocumentContentProviders.has(uri.scheme) ||
          fileSystemProviders.has(uri.scheme)
        ) {
          const useFs = !textDocumentContentProviders.has(uri.scheme) && fileSystemProviders.has(uri.scheme);
          return openVirtualDocument(uri, useFs);
        }
        return Promise.resolve(openNonFileDocument(uri));
      }
      path = pathOfUriOrPath(uriOrPathOrOptions);
    }
    if (!path) return Promise.reject(new Error('cannot open document: no path'));
    if (looksLikeUriString(path)) {
      const parsed = Uri.parse(path);
      if (parsed.scheme !== 'file') {
        if (
          textDocumentContentProviders.has(parsed.scheme) ||
          fileSystemProviders.has(parsed.scheme)
        ) {
          const useFs = !textDocumentContentProviders.has(parsed.scheme) && fileSystemProviders.has(parsed.scheme);
          return openVirtualDocument(parsed, useFs);
        }
        return Promise.resolve(openNonFileDocument(parsed));
      }
      path = parsed.path || path;
    }
    const snapshot = bridge.getDocument ? bridge.getDocument(path) : undefined;
    if (snapshot) return Promise.resolve(documentFromSnapshot(snapshot) || new TextDocument(snapshot));
    languageId = languageIdForPath(path);
    return nodeFsPromises.readFile(path, 'utf8').then(
      (text) => {
        const diskSnapshot = { path, languageId, text, version: 1 };
        return documentFromSnapshot(diskSnapshot) || new TextDocument(diskSnapshot);
      },
      () => {
        const diskSnapshot = { path, languageId, text: '', version: 1 };
        return documentFromSnapshot(diskSnapshot) || new TextDocument(diskSnapshot);
      }
    );
  },
  applyEdit(edit, _token) {
    if (!edit || typeof edit.entries !== 'function') return Promise.resolve(false);
    const entries = edit.entries() || [];
    const fileOps = Array.isArray(edit._fileOps) ? edit._fileOps : [];
    if (entries.length === 0 && fileOps.length === 0) return Promise.resolve(true);
    const edits = [];
    for (const entry of entries) {
      const path = pathOfUriOrPath(entry.uri);
      if (!path) return Promise.resolve(false);
      edits.push({
        path,
        start: serializePosition(entry.start),
        end: serializePosition(entry.end),
        text: String(entry.text === undefined || entry.text === null ? '' : entry.text),
      });
    }
    const fileOperations = [];
    for (const op of fileOps) {
      if (!op || typeof op !== 'object') continue;
      if (op.kind === 'create') {
        if (!op.path) return Promise.resolve(false);
        fileOperations.push({
          kind: 'create',
          path: op.path,
          overwrite: !!op.overwrite,
          ignoreIfExists: !!op.ignoreIfExists,
        });
      } else if (op.kind === 'delete') {
        if (!op.path) return Promise.resolve(false);
        fileOperations.push({
          kind: 'delete',
          path: op.path,
          recursive: !!op.recursive,
          ignoreIfNotExists: !!op.ignoreIfNotExists,
        });
      } else if (op.kind === 'rename') {
        if (!op.oldPath || !op.newPath) return Promise.resolve(false);
        fileOperations.push({
          kind: 'rename',
          oldPath: op.oldPath,
          newPath: op.newPath,
          overwrite: !!op.overwrite,
          ignoreIfExists: !!op.ignoreIfExists,
        });
      }
    }
    if (typeof bridge.applyWorkspaceEdit === 'function') {
      return Promise.resolve(bridge.applyWorkspaceEdit({ edits, fileOperations })).then(
        (ok) => ok === true
      );
    }
    // Fallback for old hosts: send per-file text edits.
    const promises = [];
    for (const entry of edits) {
      promises.push(bridge.requestEdit(bridge.nextId(), entry.path, [entry]));
    }
    return Promise.all(promises).then((results) => results.every((ok) => ok !== false));
  },
  async saveAll(includeUntitled) {
    const docs = (this.textDocuments || []).filter(
      (doc) => includeUntitled || (!doc.isUntitled && doc.uri && doc.uri.scheme !== 'untitled')
    );
    const savable = docs.filter((doc) => typeof doc.fileName === 'string' && doc.fileName);
    const paths = savable.map((doc) => doc.fileName);
    if (paths.length === 0) return Promise.resolve(true);
    for (const doc of savable) {
      await runWillSaveTextDocument(doc, TextDocumentSaveReason.Manual);
    }
    if (typeof bridge.saveAll === 'function') {
      return Promise.resolve(bridge.saveAll(paths)).then((ok) => ok === true);
    }
    return true;
  },
  save(uri) {
    const path = pathOfUriOrPath(uri);
    if (!path) return Promise.resolve(undefined);
    const doc = findOpenTextDocumentForSave(path);
    if (!doc) return Promise.resolve(undefined);
    return saveTextDocumentInstance(doc).then(
      (ok) => (ok ? (uri instanceof Uri ? uri : doc.uri) : undefined),
      () => undefined
    );
  },
  updateWorkspaceFolders(start, deleteCount, ...foldersToAdd) {
    if (typeof bridge.updateWorkspaceFolders !== 'function') return false;
    const serialized = foldersToAdd
      .filter((folder) => folder && typeof folder === 'object')
      .map((folder) => ({
        uri: folder.uri instanceof Uri ? folder.uri.toString() : folder.uri,
        name: folder.name === undefined || folder.name === null ? '' : String(folder.name),
      }));
    try {
      const count =
        deleteCount === undefined || deleteCount === null
          ? null
          : Math.max(0, Math.trunc(Number(deleteCount) || 0));
      return bridge.updateWorkspaceFolders(start, count, serialized) !== false;
    } catch (err) {
      bridge.log(`updateWorkspaceFolders failed: ${err && err.message ? err.message : err}`);
      return false;
    }
  },
  decode(content, options) {
    try {
      const bytes =
        content instanceof Uint8Array
          ? content
          : content instanceof ArrayBuffer
            ? new Uint8Array(content)
            : new Uint8Array(content || []);
      const encoding =
        options && typeof options === 'object' && options.encoding
          ? String(options.encoding)
          : 'utf-8';
      const Decoder = typeof TextDecoder !== 'undefined' ? TextDecoder : nodeUtil.TextDecoder;
      return Promise.resolve(new Decoder(encoding).decode(bytes));
    } catch (err) {
      return Promise.reject(err);
    }
  },
  encode(content, _options) {
    try {
      const text =
        content instanceof Uint8Array
          ? new TextDecoder('utf-8').decode(content)
          : content === undefined || content === null
            ? ''
            : String(content);
      return Promise.resolve(new TextEncoder().encode(text));
    } catch (err) {
      return Promise.reject(err);
    }
  },
  openNotebookDocument(uriOrType, content) {
    if (typeof uriOrType === 'string' && !looksLikeUriString(uriOrType) && !nodePath.isAbsolute(uriOrType)) {
      const notebookType = uriOrType;
      const uri = Uri.parse(
        `untitled:Untitled-${nextUntitledNotebookId++}.${notebookType === 'jupyter-notebook' ? 'ipynb' : 'nb'}`
      );
      const doc = createNotebookDocumentFromData(uri, notebookType, content, true);
      notebookDocumentsByUri.set(uri.toString(), doc);
      onDidOpenNotebookDocumentEmitter.fire(doc);
      return Promise.resolve(doc);
    }
    let uri;
    if (uriOrType instanceof Uri) uri = uriOrType;
    else if (typeof uriOrType === 'string') {
      uri = looksLikeUriString(uriOrType) ? Uri.parse(uriOrType) : Uri.file(uriOrType);
    } else if (uriOrType && typeof uriOrType === 'object' && typeof uriOrType.scheme === 'string') {
      uri = Uri.from(uriOrType);
    }
    if (!uri) return Promise.reject(new Error('openNotebookDocument requires a Uri'));
    const key = uri.toString();
    const existing = notebookDocumentsByUri.get(key);
    if (existing && !existing.isClosed) return Promise.resolve(existing);
    const path = uri.scheme === 'file' ? pathOfUriOrPath(uri) : undefined;
    if (!path) {
      const doc = createNotebookDocumentFromData(uri, notebookTypeForPath(uri.path || ''), undefined, false);
      notebookDocumentsByUri.set(key, doc);
      onDidOpenNotebookDocumentEmitter.fire(doc);
      return Promise.resolve(doc);
    }
    return nodeFsPromises.readFile(path, 'utf8').then(
      (text) => {
        const parsed = parseNotebookFile(uri, text);
        notebookDocumentsByUri.set(key, parsed);
        onDidOpenNotebookDocumentEmitter.fire(parsed);
        return parsed;
      },
      (err) => Promise.reject(new Error(`cannot open notebook: ${path}: ${err && err.message ? err.message : err}`))
    );
  },
  registerResourceLabelFormatter(formatter) {
    if (!formatter || typeof formatter !== 'object') {
      throw new Error('resource label formatter must be an object');
    }
    const token = {};
    resourceLabelFormatters.set(token, formatter);
    return new Disposable(() => {
      resourceLabelFormatters.delete(token);
    });
  },
  openTunnel(options) {
    if (typeof bridge.openTunnel === 'function') {
      try {
        return Promise.resolve(bridge.openTunnel(options));
      } catch (err) {
        return Promise.reject(err);
      }
    }
    return Promise.resolve(undefined);
  },
  registerRemoteAuthorityResolver(authorityPrefix, resolver) {
    if (!resolver || typeof resolver !== 'object') {
      throw new Error('remote authority resolver must be an object');
    }
    const key = String(authorityPrefix === undefined || authorityPrefix === null ? '' : authorityPrefix);
    const token = {};
    remoteAuthorityResolvers.set(key, { resolver, token });
    return new Disposable(() => {
      const current = remoteAuthorityResolvers.get(key);
      if (current && current.token === token) remoteAuthorityResolvers.delete(key);
    });
  },
  asRelativePath(pathOrUri, includeWorkspaceFolder) {
    const p = pathOfUriOrPath(pathOrUri) || '';
    const folder = p ? this.getWorkspaceFolder(pathOrUri) : undefined;
    if (!folder) return p;
    const root = folder.uri.fsPath;
    const relative = p === root ? '' : p.slice(root.length).replace(/^[\\/]/, '');
    const folders = this.workspaceFolders;
    if (includeWorkspaceFolder && Array.isArray(folders) && folders.length > 1 && relative) {
      return `${folder.name}/${relative}`;
    }
    return relative;
  },
  getWorkspaceFolder(uri) {
    const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
    const p = pathOfUriOrPath(uri);
    if (!root || !p) return undefined;
    if (p !== root && !p.startsWith(root.endsWith(nodePath.sep) ? root : root + nodePath.sep)) return undefined;
    return { uri: Uri.file(root), name: nodePath.basename(root), index: 0 };
  },
  findFiles(include, exclude, maxResults, token) {
    const resolveList = async () => {
      const root = bridge.getWorkspaceRoot ? bridge.getWorkspaceRoot() : null;
      if (!root) return [];
      const rootPath = nodePath.resolve(root);
      const normalizeSlash = (value) => String(value).split(nodePath.sep).join('/');
      const rootNorm = normalizeSlash(rootPath);
      const cancelled = () => Boolean(token && token.isCancellationRequested);
      if (cancelled()) return [];

      const includeValues = Array.isArray(include) ? include : [include === undefined ? '**/*' : include];
      const includes = [];
      for (const value of includeValues) {
        if (value && typeof value === 'object' && typeof value.pattern === 'string') {
          const rawBase = pathOfUriOrPath(value.base !== undefined ? value.base : value.baseUri);
          const base = rawBase ? nodePath.resolve(root, rawBase) : rootPath;
          includes.push({
            base,
            baseNorm: normalizeSlash(base),
            pattern: normalizeGlob(value.pattern),
            regex: globToRegExp(value.pattern),
            relativePattern: true,
          });
        } else if (typeof value === 'string' && value) {
          includes.push({
            base: rootPath,
            baseNorm: rootNorm,
            pattern: normalizeGlob(value),
            regex: globToRegExp(value),
            relativePattern: false,
          });
        }
      }
      if (includes.length === 0) {
        includes.push({
          base: rootPath,
          baseNorm: rootNorm,
          pattern: '**/*',
          regex: globToRegExp('**/*'),
          relativePattern: false,
        });
      }

      const excludeValues = [];
      const addExclude = (value) => {
        if (!value) return;
        if (typeof value === 'string') {
          excludeValues.push({
            baseNorm: rootNorm,
            pattern: normalizeGlob(value),
            regex: globToRegExp(value),
            relativePattern: false,
          });
        } else if (value && typeof value === 'object') {
          if (typeof value.pattern === 'string') {
            const rawBase = pathOfUriOrPath(value.base !== undefined ? value.base : value.baseUri);
            const base = rawBase ? nodePath.resolve(root, rawBase) : rootPath;
            excludeValues.push({
              baseNorm: normalizeSlash(base),
              pattern: normalizeGlob(value.pattern),
              regex: globToRegExp(value.pattern),
              relativePattern: true,
            });
          } else if (Array.isArray(value)) {
            for (const item of value) addExclude(item);
          } else {
            for (const [pattern, enabled] of Object.entries(value)) {
              if (enabled) addExclude(pattern);
            }
          }
        }
      };
      if (Array.isArray(exclude)) for (const item of exclude) addExclude(item);
      else addExclude(exclude);

      const isExcluded = (fullNorm, relRoot, isDir) => {
        for (const spec of excludeValues) {
          let relFromBase = relRoot;
          if (spec.relativePattern) {
            if (fullNorm.startsWith(`${spec.baseNorm}/`)) {
              relFromBase = fullNorm.slice(spec.baseNorm.length + 1);
            } else {
              continue;
            }
          }
          if (spec.regex.test(relFromBase)) return true;
          if (isDir && spec.regex.test(`${relFromBase}/`)) return true;
          if (!spec.relativePattern && spec.pattern && !spec.pattern.includes('/')) {
            if (spec.regex.test(nodePath.posix.basename(fullNorm))) return true;
          }
          if (spec.relativePattern && isDir && spec.pattern && !spec.pattern.includes('/')) {
            if (spec.regex.test(nodePath.posix.basename(fullNorm))) return true;
          }
        }
        return false;
      };

      const matchesInclude = (fullNorm, basename) => {
        for (const spec of includes) {
          let relFromBase = null;
          if (fullNorm === spec.baseNorm) relFromBase = '';
          else if (fullNorm.startsWith(`${spec.baseNorm}/`)) {
            relFromBase = fullNorm.slice(spec.baseNorm.length + 1);
          }
          if (relFromBase === null) continue;
          if (spec.regex.test(relFromBase)) return true;
          if (!spec.pattern.includes('/') && spec.regex.test(basename)) return true;
          if (spec.pattern.startsWith('/') && spec.regex.test(`/${fullNorm}`)) return true;
        }
        return false;
      };

      const limit = typeof maxResults === 'number' && maxResults > 0 ? maxResults : 10000;
      const out = [];
      const seen = new Set();
      const walkedBases = new Set();
      const walk = async (dir) => {
        if (out.length >= limit || cancelled()) return;
        let entries;
        try {
          entries = await nodeFsPromises.readdir(dir, { withFileTypes: true });
        } catch (_err) {
          return;
        }
        entries.sort((a, b) => String(a.name).localeCompare(String(b.name)));
        for (const entry of entries) {
          if (out.length >= limit || cancelled()) return;
          const name = String(entry.name);
          if (name === 'node_modules' || name === '.git') continue;
          const full = nodePath.join(dir, name);
          const fullNorm = normalizeSlash(full);
          const relRoot = normalizeSlash(nodePath.relative(rootPath, full));
          const isDir = entry.isDirectory();
          if (isExcluded(fullNorm, relRoot, isDir)) continue;
          if (isDir) {
            await walk(full);
          } else if (entry.isFile() || entry.isSymbolicLink()) {
            if (matchesInclude(fullNorm, name) && !seen.has(fullNorm)) {
              seen.add(fullNorm);
              out.push(Uri.file(full));
            }
          }
        }
      };
      for (const spec of includes) {
        if (out.length >= limit || cancelled()) break;
        const base = spec.base;
        if (walkedBases.has(base)) continue;
        walkedBases.add(base);
        await walk(base);
      }
      if (cancelled()) return [];
      return out.slice(0, limit);
    };
    return resolveList().catch(() => []);
  },
  findFiles2(include, options, token) {
    const opts = options && typeof options === 'object' ? options : {};
    return this.findFiles(include, opts.exclude, opts.maxResults, token);
  },
  findTextInFiles2(query, options, token) {
    const opts = options && typeof options === 'object' ? options : {};
    const pattern =
      query && typeof query === 'object'
        ? query.pattern === undefined || query.pattern === null
          ? ''
          : String(query.pattern)
        : String(query === undefined || query === null ? '' : query);
    const isRegExp = Boolean(query && typeof query === 'object' && query.isRegExp);
    const cancelled = () => Boolean(token && token.isCancellationRequested);
    const maxResults =
      typeof opts.maxResults === 'number' && opts.maxResults > 0 ? opts.maxResults : 10000;
    let limitHit = false;
    let completeResolve;
    const complete = new Promise((resolve) => {
      completeResolve = resolve;
    });
    let matcher;
    try {
      const source = isRegExp ? pattern : pattern.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
      matcher = new RegExp(source, 'g');
    } catch (_err) {
      matcher = null;
    }
    const include = opts.include === undefined ? '**/*' : opts.include;
    const results = (async function* () {
      try {
        if (!matcher || !pattern) return;
        const files = await workspace.findFiles(include, opts.exclude, 0, token);
        let yielded = 0;
        for (const uri of files || []) {
          if (cancelled()) break;
          if (yielded >= maxResults) {
            limitHit = true;
            break;
          }
          const filePath = pathOfUriOrPath(uri);
          if (!filePath) continue;
          let text;
          try {
            const stat = await nodeFsPromises.stat(filePath);
            if (!stat.isFile() || stat.size > 4 * 1024 * 1024) continue;
            text = await nodeFsPromises.readFile(filePath, 'utf8');
          } catch (_err) {
            continue;
          }
          if (text.includes('\0')) continue;
          const lines = text.split(/\r?\n/);
          for (let lineIndex = 0; lineIndex < lines.length; lineIndex++) {
            if (cancelled()) break;
            if (yielded >= maxResults) {
              limitHit = true;
              break;
            }
            const line = lines[lineIndex];
            if (!line) continue;
            matcher.lastIndex = 0;
            const ranges = [];
            let match;
            while ((match = matcher.exec(line)) !== null) {
              if (match[0].length === 0) {
                matcher.lastIndex += 1;
                if (matcher.lastIndex > line.length) break;
                continue;
              }
              const start = match.index;
              const end = start + match[0].length;
              ranges.push({
                sourceRange: new Range(lineIndex, start, lineIndex, end),
                previewRange: new Range(0, start, 0, end),
              });
              if (ranges.length >= 100) break;
            }
            if (ranges.length === 0) continue;
            yielded += 1;
            yield {
              uri,
              ranges,
              previewText: line,
            };
          }
        }
      } finally {
        completeResolve({ limitHit });
      }
    })();
    return { results, complete };
  },
  findTextInFiles(query, options, callback, token) {
    const opts = options && typeof options === 'object' ? options : {};
    const search = this.findTextInFiles2(query, opts, token);
    const run = async () => {
      try {
        for await (const match of search.results) {
          if (cancelled) break;
          if (typeof callback === 'function') {
            const first = Array.isArray(match.ranges) && match.ranges[0];
            callback({
              uri: match.uri,
              range: first ? first.sourceRange : new Range(0, 0, 0, 0),
              preview: {
                text: match.previewText,
                matches: (match.ranges || []).map((entry) => entry.previewRange),
              },
            });
          }
        }
      } finally {
        await search.complete;
      }
    };
    return run();
  },
  registerNotebookSerializer(notebookType, serializer, options) {
    const id = String(notebookType === undefined || notebookType === null ? '' : notebookType).trim();
    if (!id) throw new Error('notebook type must be a non-empty string');
    if (!serializer || typeof serializer !== 'object') {
      throw new Error('notebook serializer must be an object');
    }
    return registerNotebookSerializerImpl(id, serializer, options);
  },
  registerAITextSearchProvider(scheme, provider) {
    const id = String(scheme === undefined || scheme === null ? '' : scheme).trim();
    if (!id) throw new Error('AI text search provider scheme must be a non-empty string');
    if (!provider || typeof provider !== 'object') {
      throw new Error('AI text search provider must be an object');
    }
    const token = {};
    aiTextSearchProviders.set(id, { provider, token });
    return new Disposable(() => {
      const current = aiTextSearchProviders.get(id);
      if (current && current.token === token) aiTextSearchProviders.delete(id);
    });
  },
  fs: wrapFileSystemApi({
    async readFile(uri) {
      const provider = providerForUri('readFile', uriFromUnknown(uri));
      if (provider) return new Uint8Array(await Promise.resolve(provider.readFile(uriFromUnknown(uri))));
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.readFile requires a file URI');
      return new Uint8Array(await nodeFsPromises.readFile(path));
    },
    async writeFile(uri, content) {
      const provider = providerForUri('writeFile', uriFromUnknown(uri));
      if (provider) {
        return Promise.resolve(provider.writeFile(uriFromUnknown(uri), new Uint8Array(content), { create: true, overwrite: true }));
      }
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.writeFile requires a file URI');
      await nodeFsPromises.mkdir(nodePath.dirname(path), { recursive: true });
      await nodeFsPromises.writeFile(path, Buffer.from(content));
    },
    async appendFile(uri, content) {
      const provider = providerForUri('writeFile', uriFromUnknown(uri));
      if (provider) {
        const target = uriFromUnknown(uri);
        let existing = new Uint8Array();
        try {
          existing = new Uint8Array(await Promise.resolve(provider.readFile(target)));
        } catch (_err) {
          existing = new Uint8Array();
        }
        const addition = new Uint8Array(content);
        const merged = new Uint8Array(existing.length + addition.length);
        merged.set(existing, 0);
        merged.set(addition, existing.length);
        return Promise.resolve(provider.writeFile(target, merged, { create: true, overwrite: true }));
      }
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.appendFile requires a file URI');
      await nodeFsPromises.mkdir(nodePath.dirname(path), { recursive: true });
      await nodeFsPromises.appendFile(path, Buffer.from(content));
    },
    async stat(uri) {
      const provider = providerForUri('stat', uriFromUnknown(uri));
      if (provider) return Promise.resolve(provider.stat(uriFromUnknown(uri)));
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
      const provider = providerForUri('readDirectory', uriFromUnknown(uri));
      if (provider) return Promise.resolve(provider.readDirectory(uriFromUnknown(uri)));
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
      const provider = providerForUri('createDirectory', uriFromUnknown(uri));
      if (provider) return Promise.resolve(provider.createDirectory(uriFromUnknown(uri)));
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.createDirectory requires a directory URI');
      await nodeFsPromises.mkdir(path, { recursive: true });
    },
    async delete(uri, options) {
      const provider = providerForUri('delete', uriFromUnknown(uri));
      if (provider) {
        return Promise.resolve(
          provider.delete(uriFromUnknown(uri), {
            recursive: Boolean(options && options.recursive),
            useTrash: Boolean(options && options.useTrash),
          })
        );
      }
      const path = pathOfUriOrPath(uri);
      if (!path) throw new Error('fs.delete requires a file URI');
      await nodeFsPromises.rm(path, { recursive: Boolean(options && options.recursive), force: true });
    },
    async rename(source, target, options) {
      const provider = providerForUri('rename', uriFromUnknown(source));
      if (provider) {
        return Promise.resolve(
          provider.rename(uriFromUnknown(source), uriFromUnknown(target), {
            overwrite: Boolean(options && options.overwrite),
          })
        );
      }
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
      const providerSource = uriFromUnknown(source);
      const providerTarget = uriFromUnknown(target);
      if (providerSource && providerTarget && providerSource.scheme === providerTarget.scheme) {
        const provider = providerForUri('copy', providerSource);
        if (provider) {
          return Promise.resolve(
            provider.copy(providerSource, providerTarget, {
              overwrite: Boolean(options && options.overwrite),
            })
          );
        }
        const readProvider = providerForUri('readFile', providerSource);
        const writeProvider = providerForUri('writeFile', providerTarget);
        if (readProvider && writeProvider) {
          const bytes = new Uint8Array(await Promise.resolve(readProvider.readFile(providerSource)));
          return Promise.resolve(writeProvider.writeFile(providerTarget, bytes, { create: true, overwrite: true }));
        }
      }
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
    isWritableFileSystem(scheme) {
      const key = String(scheme || '');
      if (key === 'file') return true;
      const entry = fileSystemProviders.get(key);
      if (!entry) return undefined;
      return entry.options && entry.options.isWritable !== undefined ? Boolean(entry.options.isWritable) : true;
    },
  }),
  createFileSystemWatcher(
    globPattern,
    ignoreCreateEvents,
    ignoreChangeEvents,
    ignoreDeleteEvents
  ) {
    return createFileSystemWatcher(
      globPattern,
      ignoreCreateEvents,
      ignoreChangeEvents,
      ignoreDeleteEvents
    );
  },
  registerTaskProvider(type, provider) {
    return tasks.registerTaskProvider(type, provider);
  },
  registerUriHandler(provider) {
    return registerUriHandler(provider);
  },
  registerTextDocumentContentProvider(scheme, provider) {
    return registerTextDocumentContentProvider(scheme, provider);
  },
  registerFileSystemProvider(scheme, provider, options) {
    return registerFileSystemProvider(scheme, provider, options);
  },
  registerPortAttributesProvider(_selector, _provider) {
    const token = {};
    portAttributesProviders.set(token, { selector: _selector, provider: _provider });
    return new Disposable(() => {
      portAttributesProviders.delete(token);
    });
  },
  registerQuickDiffProvider(_schemeOrOptions, _provider) {
    return noopDisposable();
  },
  onDidChangeConfiguration: onDidChangeConfigurationEmitter.event,
  onDidOpenTextDocument: onDidOpenTextDocumentEmitter.event,
  onDidChangeTextDocument: onDidChangeTextDocumentEmitter.event,
  onWillSaveTextDocument: onWillSaveTextDocumentEmitter.event,
  onDidSaveTextDocument: onDidSaveTextDocumentEmitter.event,
  onDidCloseTextDocument: onDidCloseTextDocumentEmitter.event,
  onWillSaveNotebookDocument: onWillSaveNotebookDocumentEmitter.event,
  onDidChangeWorkspaceFolders: onDidChangeWorkspaceFoldersEmitter.event,
  onDidCreateFiles: onDidCreateFilesEmitter.event,
  onDidDeleteFiles: onDidDeleteFilesEmitter.event,
  onDidRenameFiles: onDidRenameFilesEmitter.event,
  onWillCreateFiles: onWillCreateFilesEmitter.event,
  onWillDeleteFiles: onWillDeleteFilesEmitter.event,
  onWillRenameFiles: onWillRenameFilesEmitter.event,
};

const activeDiagnosticCollections = new Set();
let generatedDiagnosticCollectionId = 0;

function normalizeDiagnosticUri(value) {
  let candidate = value;
  if (
    candidate &&
    typeof candidate === 'object' &&
    !(candidate instanceof Uri) &&
    candidate.uri !== undefined
  ) {
    candidate = candidate.uri;
  }
  let uri = uriFromUnknown(candidate);
  if (!uri) {
    const key =
      candidate && typeof candidate.toString === 'function'
        ? candidate.toString()
        : String(candidate === undefined || candidate === null ? '' : candidate);
    uri = Uri.parse(key);
  }
  return { key: uri.toString(), uri };
}

function normalizeDiagnosticCode(code) {
  if (code === undefined || code === null) return undefined;
  if (typeof code === 'object' && !Array.isArray(code)) {
    const normalized = { ...code };
    if (normalized.target !== undefined && normalized.target !== null) {
      const target = uriFromUnknown(normalized.target);
      if (target) normalized.target = target;
    }
    return normalized;
  }
  return code;
}

function normalizeDiagnosticRelatedInformation(info) {
  if (!info || typeof info !== 'object') return info;
  const rawLocation = info.location;
  let location = rawLocation;
  if (rawLocation && typeof rawLocation === 'object') {
    const hasUri = rawLocation.uri !== undefined && rawLocation.uri !== null;
    const hasRange = rawLocation.range !== undefined && rawLocation.range !== null;
    if (hasUri && hasRange) {
      const uriInfo = normalizeDiagnosticUri(rawLocation.uri);
      let range;
      try {
        range = asRange(rawLocation.range);
      } catch (_err) {
        range = new Range(0, 0, 0, 0);
      }
      if (
        !(rawLocation instanceof Location) ||
        rawLocation.uri !== uriInfo.uri ||
        rawLocation.range !== range
      ) {
        location = new Location(uriInfo.uri, range);
      }
    }
  }
  if (info instanceof DiagnosticRelatedInformation && info.location === location) {
    return info;
  }
  return new DiagnosticRelatedInformation(location, info.message);
}

function normalizeDiagnostic(diag) {
  const source = diag && typeof diag === 'object' ? diag : {};
  let range;
  try {
    range =
      source.range !== undefined && source.range !== null
        ? asRange(source.range)
        : new Range(0, 0, 0, 0);
  } catch (_err) {
    range = new Range(0, 0, 0, 0);
  }
  if (source instanceof Diagnostic && source.range instanceof Range) {
    let needsClone = false;
    if (Array.isArray(source.relatedInformation)) {
      for (const info of source.relatedInformation) {
        if (
          !(info instanceof DiagnosticRelatedInformation) ||
          !(info.location instanceof Location) ||
          !(info.location.range instanceof Range) ||
          !(info.location.uri instanceof Uri)
        ) {
          needsClone = true;
          break;
        }
      }
    }
    if (!needsClone) return source;
  }
  const message =
    source.message === undefined || source.message === null ? '' : String(source.message);
  const severity =
    typeof source.severity === 'number' && Number.isFinite(source.severity) ? source.severity : 0;
  const normalized = new Diagnostic(range, message, severity);
  normalized.source =
    source.source === undefined || source.source === null ? undefined : String(source.source);
  normalized.code = normalizeDiagnosticCode(source.code);
  normalized.relatedInformation = Array.isArray(source.relatedInformation)
    ? source.relatedInformation.map(normalizeDiagnosticRelatedInformation)
    : undefined;
  normalized.tags = Array.isArray(source.tags) ? source.tags.slice() : undefined;
  return normalized;
}

function serializeDiagnosticForBridge(diag) {
  const range = diag && diag.range ? diag.range : {};
  const start = range.start || {};
  const end = range.end || {};
  let code;
  if (diag && diag.code !== undefined && diag.code !== null) {
    if (
      typeof diag.code === 'object' &&
      diag.code.value !== undefined &&
      diag.code.value !== null
    ) {
      code = String(diag.code.value);
    } else {
      code = String(diag.code);
    }
  }
  const severity =
    diag && typeof diag.severity === 'number' && Number.isFinite(diag.severity)
      ? Math.max(0, Math.min(255, Math.trunc(diag.severity)))
      : 0;
  const position = (value) => {
    const line = Number(value && value.line);
    const character = Number(value && value.character);
    return {
      line: Number.isFinite(line)
        ? Math.max(0, Math.min(4294967295, Math.trunc(line)))
        : 0,
      character: Number.isFinite(character)
        ? Math.max(0, Math.min(4294967295, Math.trunc(character)))
        : 0,
    };
  };
  return {
    start: position(start),
    end: position(end),
    severity,
    message: diag && diag.message !== undefined && diag.message !== null ? String(diag.message) : '',
    source:
      diag && diag.source !== undefined && diag.source !== null
        ? String(diag.source)
        : undefined,
    code,
  };
}

function diagnosticSignature(diag) {
  const range = diag && diag.range ? diag.range : {};
  const start = range.start || {};
  const end = range.end || {};
  let code;
  if (diag && diag.code && typeof diag.code === 'object') {
    code = {
      value:
        diag.code.value === undefined || diag.code.value === null
          ? null
          : String(diag.code.value),
      target:
        diag.code.target === undefined || diag.code.target === null
          ? null
          : typeof diag.code.target.toString === 'function'
            ? diag.code.target.toString()
            : String(diag.code.target),
    };
  } else {
    code =
      diag && diag.code !== undefined && diag.code !== null ? String(diag.code) : null;
  }
  const relatedInformation =
    diag && Array.isArray(diag.relatedInformation)
      ? diag.relatedInformation.map((info) => {
          const location = info && info.location ? info.location : {};
          const locationRange = location.range || {};
          const locationStart = locationRange.start || {};
          const locationEnd = locationRange.end || {};
          return {
            uri:
              location.uri === undefined || location.uri === null
                ? null
                : typeof location.uri.toString === 'function'
                  ? location.uri.toString()
                  : String(location.uri),
            range: [
              Number(locationStart.line) || 0,
              Number(locationStart.character) || 0,
              Number(locationEnd.line) || 0,
              Number(locationEnd.character) || 0,
            ],
            message: info && info.message !== undefined ? String(info.message) : '',
          };
        })
      : null;
  return {
    start: [Number(start.line) || 0, Number(start.character) || 0],
    end: [Number(end.line) || 0, Number(end.character) || 0],
    severity: diag && typeof diag.severity === 'number' ? diag.severity : 0,
    message:
      diag && diag.message !== undefined && diag.message !== null ? String(diag.message) : '',
    source:
      diag && diag.source !== undefined && diag.source !== null
        ? String(diag.source)
        : null,
    code,
    tags: diag && Array.isArray(diag.tags) ? diag.tags.slice() : null,
    relatedInformation,
  };
}

function aggregateDiagnosticsForKey(key) {
  const list = [];
  for (const state of activeDiagnosticCollections) {
    const entries = state.map.get(key);
    if (!entries || entries.length === 0) continue;
    for (const diagnostic of entries) list.push(diagnostic);
  }
  return list;
}

function diagnosticUriForKey(key, preferredState, hints) {
  if (hints && hints.has(key)) return hints.get(key);
  if (preferredState && preferredState.uris.has(key)) {
    return preferredState.uris.get(key);
  }
  for (const state of activeDiagnosticCollections) {
    if (state.uris.has(key)) return state.uris.get(key);
  }
  return Uri.parse(key);
}

function runDiagnosticMutation(state, keys, hints, mutate) {
  const orderedKeys = [];
  const seen = new Set();
  for (const key of keys) {
    if (seen.has(key)) continue;
    seen.add(key);
    orderedKeys.push(key);
  }
  const before = new Map();
  for (const key of orderedKeys) {
    const list = aggregateDiagnosticsForKey(key);
    before.set(key, JSON.stringify(list.map(diagnosticSignature)));
  }
  mutate();
  const changed = [];
  for (const key of orderedKeys) {
    const list = aggregateDiagnosticsForKey(key);
    const after = JSON.stringify(list.map(diagnosticSignature));
    if (after === before.get(key)) continue;
    changed.push({
      key,
      uri: diagnosticUriForKey(key, state, hints),
      list,
    });
  }
  for (const entry of changed) {
    const path = pathOfUriOrPath(entry.uri);
    if (!path) continue;
    bridge.send({
      type: 'diagnostics',
      path,
      diagnostics: entry.list.map(serializeDiagnosticForBridge),
    });
  }
  if (changed.length > 0) {
    const uris = [];
    const seenUris = new Set();
    for (const entry of changed) {
      const uriKey =
        entry.uri && typeof entry.uri.toString === 'function'
          ? entry.uri.toString()
          : entry.key;
      if (seenUris.has(uriKey)) continue;
      seenUris.add(uriKey);
      uris.push(entry.uri);
    }
    try {
      onDidChangeDiagnosticsEmitter.fire({ uris });
    } catch (_err) {
      // Listener failures must not break diagnostic publishing.
    }
  }
  return changed;
}

function diagnosticCollection(name) {
  const collectionName =
    name === undefined || name === null || name === ''
      ? `_generated_diagnostic_collection_name_#${generatedDiagnosticCollectionId++}`
      : String(name);
  const map = new Map();
  const uris = new Map();
  const onChangeEmitter = new EventEmitter();
  const state = { map, uris };
  activeDiagnosticCollections.add(state);
  let disposed = false;

  const collection = {
    get name() {
      return collectionName;
    },
    onDidChange: onChangeEmitter.event,
    set(uriOrEntries, diagnostics) {
      if (disposed) return;
      if (uriOrEntries === undefined || uriOrEntries === null) {
        collection.clear();
        return;
      }
      if (Array.isArray(uriOrEntries)) {
        const hints = new Map();
        const grouped = new Map();
        for (const pair of uriOrEntries) {
          if (!Array.isArray(pair) || pair[0] === undefined || pair[0] === null) continue;
          const info = normalizeDiagnosticUri(pair[0]);
          if (!grouped.has(info.key)) {
            hints.set(info.key, info.uri);
            grouped.set(info.key, []);
          }
          const target = grouped.get(info.key);
          const incoming = pair[1];
          if (incoming === undefined || incoming === null) {
            target.length = 0;
          } else if (Array.isArray(incoming)) {
            for (const diagnostic of incoming) target.push(normalizeDiagnostic(diagnostic));
          }
        }
        const keys = Array.from(grouped.keys());
        if (keys.length === 0) return;
        runDiagnosticMutation(state, keys, hints, () => {
          for (const key of keys) {
            map.set(key, grouped.get(key));
            uris.set(key, hints.get(key));
          }
        });
        onChangeEmitter.fire(keys.map((key) => hints.get(key)));
        return;
      }
      const info = normalizeDiagnosticUri(uriOrEntries);
      if (diagnostics === undefined || diagnostics === null) {
        collection.delete(uriOrEntries);
        return;
      }
      const list = Array.isArray(diagnostics)
        ? diagnostics.map(normalizeDiagnostic)
        : [];
      const hints = new Map([[info.key, info.uri]]);
      runDiagnosticMutation(state, [info.key], hints, () => {
        map.set(info.key, list);
        uris.set(info.key, info.uri);
      });
      onChangeEmitter.fire([info.uri]);
    },
    get(uri) {
      if (disposed) return [];
      const { key } = normalizeDiagnosticUri(uri);
      const list = map.get(key);
      return list ? list.slice() : [];
    },
    has(uri) {
      if (disposed) return false;
      const { key } = normalizeDiagnosticUri(uri);
      return map.has(key);
    },
    delete(uri) {
      if (disposed) return;
      const info = normalizeDiagnosticUri(uri);
      if (!map.has(info.key)) return;
      const storedUri = uris.get(info.key) || info.uri;
      const hints = new Map([[info.key, storedUri]]);
      runDiagnosticMutation(state, [info.key], hints, () => {
        map.delete(info.key);
        uris.delete(info.key);
      });
      onChangeEmitter.fire([storedUri]);
    },
    clear() {
      if (disposed) return;
      const keys = Array.from(map.keys());
      if (keys.length === 0) return;
      const hints = new Map();
      for (const key of keys) hints.set(key, uris.get(key) || Uri.parse(key));
      runDiagnosticMutation(state, keys, hints, () => {
        map.clear();
        uris.clear();
      });
      onChangeEmitter.fire(keys.map((key) => hints.get(key)));
    },
    forEach(callback, thisArg) {
      if (disposed) return;
      for (const [key, list] of map) {
        callback.call(thisArg, uris.get(key) || Uri.parse(key), list.slice(), collection);
      }
    },
    *[Symbol.iterator]() {
      if (disposed) return;
      for (const [key, list] of map) {
        yield [uris.get(key) || Uri.parse(key), list.slice()];
      }
    },
    dispose() {
      if (disposed) return;
      const keys = Array.from(map.keys());
      const hints = new Map();
      for (const key of keys) hints.set(key, uris.get(key) || Uri.parse(key));
      runDiagnosticMutation(state, keys, hints, () => {
        activeDiagnosticCollections.delete(state);
        map.clear();
        uris.clear();
        disposed = true;
      });
      if (keys.length > 0) {
        onChangeEmitter.fire(keys.map((key) => hints.get(key)));
      }
      onChangeEmitter.dispose();
    },
  };
  return collection;
}

function registerLanguageProvider(kind, selector, provider, extra) {
  if (!provider || typeof provider !== 'object') {
    throw new Error(`register ${kind} provider requires a provider object`);
  }
  const token = {};
  const id = bridge.registerLanguageProvider(kind, selector, provider, token, extra);
  return new Disposable(() => {
    bridge.unregisterLanguageProvider(id, token);
  });
}

function serializeRegexSource(value) {
  if (value === undefined || value === null) return undefined;
  if (value instanceof RegExp) return value.source;
  if (typeof value === 'string') return value;
  if (typeof value === 'object' && typeof value.source === 'string') return value.source;
  return undefined;
}

function serializeLanguageConfiguration(configuration) {
  const source =
    configuration && typeof configuration === 'object' && !Array.isArray(configuration)
      ? configuration
      : {};
  const out = {};
  if (source.comments && typeof source.comments === 'object') {
    const comments = {};
    const lineComment = source.comments.lineComment;
    if (typeof lineComment === 'string') {
      comments.lineComment = lineComment;
    } else if (
      lineComment &&
      typeof lineComment === 'object' &&
      typeof lineComment.comment === 'string'
    ) {
      comments.lineComment = { comment: lineComment.comment };
      if (lineComment.noIndent !== undefined) {
        comments.lineComment.noIndent = Boolean(lineComment.noIndent);
      }
    }
    const blockComment = source.comments.blockComment;
    if (
      Array.isArray(blockComment) &&
      blockComment.length >= 2 &&
      typeof blockComment[0] === 'string' &&
      typeof blockComment[1] === 'string'
    ) {
      comments.blockComment = [blockComment[0], blockComment[1]];
    }
    if (Object.keys(comments).length > 0) out.comments = comments;
  }
  if (Array.isArray(source.brackets)) {
    out.brackets = source.brackets
      .filter(
        (pair) =>
          Array.isArray(pair) &&
          pair.length >= 2 &&
          typeof pair[0] === 'string' &&
          typeof pair[1] === 'string'
      )
      .map((pair) => [pair[0], pair[1]]);
  }
  if (Array.isArray(source.autoClosingPairs)) {
    const pairs = [];
    for (const item of source.autoClosingPairs) {
      let open;
      let close;
      let notIn;
      if (Array.isArray(item) && typeof item[0] === 'string' && typeof item[1] === 'string') {
        open = item[0];
        close = item[1];
        if (Array.isArray(item[2])) notIn = item[2];
      } else if (
        item &&
        typeof item === 'object' &&
        typeof item.open === 'string' &&
        typeof item.close === 'string'
      ) {
        open = item.open;
        close = item.close;
        if (Array.isArray(item.notIn)) notIn = item.notIn;
      } else {
        continue;
      }
      const pair = { open, close };
      if (Array.isArray(notIn)) {
        const values = notIn
          .map((value) => Number(value))
          .filter((value) => Number.isFinite(value));
        if (values.length > 0) pair.notIn = values;
      }
      pairs.push(pair);
    }
    out.autoClosingPairs = pairs;
  }
  const wordPattern = serializeRegexSource(source.wordPattern);
  if (wordPattern !== undefined) out.wordPattern = wordPattern;
  if (source.indentationRules && typeof source.indentationRules === 'object') {
    const rules = {};
    for (const key of [
      'increaseIndentPattern',
      'decreaseIndentPattern',
      'indentNextLinePattern',
      'unIndentedLinePattern',
    ]) {
      const value = serializeRegexSource(source.indentationRules[key]);
      if (value !== undefined) rules[key] = value;
    }
    out.indentationRules = rules;
  }
  if (Array.isArray(source.onEnterRules)) {
    const rules = [];
    for (const rule of source.onEnterRules) {
      if (!rule || typeof rule !== 'object') continue;
      const beforeText = serializeRegexSource(rule.beforeText);
      if (beforeText === undefined) continue;
      const normalized = { beforeText };
      const afterText = serializeRegexSource(rule.afterText);
      if (afterText !== undefined) normalized.afterText = afterText;
      const previousLineText = serializeRegexSource(rule.previousLineText);
      if (previousLineText !== undefined) normalized.previousLineText = previousLineText;
      const action = rule.action && typeof rule.action === 'object' ? rule.action : {};
      const normalizedAction = {
        indentAction: Number.isFinite(Number(action.indentAction))
          ? Number(action.indentAction)
          : 0,
      };
      if (typeof action.appendText === 'string') normalizedAction.appendText = action.appendText;
      if (action.removeText !== undefined) {
        normalizedAction.removeText = Math.max(0, Math.trunc(Number(action.removeText) || 0));
      }
      normalized.action = normalizedAction;
      rules.push(normalized);
    }
    out.onEnterRules = rules;
  }
  return out;
}

const languages = {
  registerCompletionItemProvider: (selector, provider, ...triggerCharacters) =>
    registerLanguageProvider('completion', selector, provider, { triggerCharacters }),
  registerInlineCompletionItemProvider: (selector, provider) =>
    registerLanguageProvider('inlineCompletion', selector, provider),
  registerInlineValuesProvider: (_selector, provider) => {
    if (!provider || typeof provider !== 'object') {
      throw new Error('register inlineValues provider requires a provider object');
    }
    return noopDisposable();
  },
  getTokenInformationAtPosition(document, position) {
    try {
      const pos = asPosition(position);
      const lineLength =
        document && typeof document.lineAt === 'function'
          ? document.lineAt(Math.min(pos.line, Math.max(0, document.lineCount - 1))).text.length
          : pos.character;
      return Promise.resolve({
        type: StandardTokenType.Other,
        range: new Range(pos.line, 0, pos.line, Math.max(pos.character, lineLength)),
      });
    } catch (err) {
      return Promise.reject(err);
    }
  },
  registerHoverProvider: (selector, provider) => registerLanguageProvider('hover', selector, provider),
  registerDefinitionProvider: (selector, provider) =>
    registerLanguageProvider('definition', selector, provider),
  registerDeclarationProvider: (selector, provider) =>
    registerLanguageProvider('declaration', selector, provider),
  registerTypeDefinitionProvider: (selector, provider) =>
    registerLanguageProvider('typeDefinition', selector, provider),
  registerImplementationProvider: (selector, provider) =>
    registerLanguageProvider('implementation', selector, provider),
  registerReferenceProvider: (selector, provider) =>
    registerLanguageProvider('references', selector, provider),
  registerDocumentSymbolProvider: (selector, provider) =>
    registerLanguageProvider('documentSymbol', selector, provider),
  registerWorkspaceSymbolProvider(selectorOrProvider, maybeProvider) {
    if (maybeProvider === undefined) {
      return registerLanguageProvider('workspaceSymbol', '*', selectorOrProvider);
    }
    return registerLanguageProvider('workspaceSymbol', selectorOrProvider, maybeProvider);
  },
  registerDocumentHighlightProvider: (selector, provider) =>
    registerLanguageProvider('documentHighlight', selector, provider),
  registerCodeActionsProvider: (selector, provider) =>
    registerLanguageProvider('codeAction', selector, provider),
  registerCodeLensProvider: (selector, provider) =>
    registerLanguageProvider('codeLens', selector, provider),
  registerDocumentFormattingEditProvider: (selector, provider) =>
    registerLanguageProvider('formatting', selector, provider),
  registerDocumentRangeFormattingEditProvider: (selector, provider) =>
    registerLanguageProvider('rangeFormatting', selector, provider),
  registerRenameProvider: (selector, provider) =>
    registerLanguageProvider('rename', selector, provider),
  registerOnTypeFormattingEditProvider: (selector, provider, firstTriggerCharacter, ...moreTriggerCharacters) =>
    registerLanguageProvider('onTypeFormatting', selector, provider, {
      triggerCharacters: [firstTriggerCharacter, ...moreTriggerCharacters].filter(
        (ch) => typeof ch === 'string' && ch.length > 0
      ),
    }),
  registerDocumentLinkProvider: (selector, provider) =>
    registerLanguageProvider('documentLink', selector, provider),
  registerSelectionRangeProvider: (selector, provider) =>
    registerLanguageProvider('selectionRange', selector, provider),
  registerCallHierarchyProvider: (selector, provider) =>
    registerLanguageProvider('callHierarchy', selector, provider),
  registerTypeHierarchyProvider: (selector, provider) =>
    registerLanguageProvider('typeHierarchy', selector, provider),
  registerFoldingRangeProvider: (selector, provider) =>
    registerLanguageProvider('foldingRange', selector, provider),
  registerInlayHintsProvider: (selector, provider) =>
    registerLanguageProvider('inlayHints', selector, provider),
  registerSignatureHelpProvider: (selector, provider, ...triggerCharacters) =>
    registerLanguageProvider('signatureHelp', selector, provider, {
      triggerCharacters,
    }),
  registerDocumentSemanticTokensProvider: (selector, provider, legend) =>
    registerLanguageProvider('documentSemanticTokens', selector, provider, { legend }),
  registerDocumentRangeSemanticTokensProvider: (selector, provider, legend) =>
    registerLanguageProvider('documentRangeSemanticTokens', selector, provider, { legend }),
  registerColorProvider: (selector, provider) =>
    registerLanguageProvider('documentColor', selector, provider),
  registerLinkedEditingRangeProvider: (selector, provider) =>
    registerLanguageProvider('linkedEditingRange', selector, provider),
  registerDocumentDropEditProvider: (_selector, _provider, _metadata) => noopDisposable(),
  registerDocumentPasteEditProvider: (_selector, _provider, _metadata) => noopDisposable(),
  createLanguageStatusItem(id, selector) {
    return createLanguageStatusItem(id, selector);
  },
  createDiagnosticCollection: diagnosticCollection,
  getDiagnostics(resource) {
    if (resource !== undefined && resource !== null) {
      const { key } = normalizeDiagnosticUri(resource);
      return aggregateDiagnosticsForKey(key);
    }
    const index = new Map();
    const results = [];
    for (const state of activeDiagnosticCollections) {
      for (const [key, list] of state.map) {
        if (!list || list.length === 0) continue;
        let entryIndex = index.get(key);
        if (entryIndex === undefined) {
          entryIndex = results.length;
          index.set(key, entryIndex);
          const uri = state.uris.get(key) || diagnosticUriForKey(key, state);
          results.push([uri, []]);
        }
        const target = results[entryIndex][1];
        for (const diagnostic of list) target.push(diagnostic);
      }
    }
    return results;
  },
  setLanguageConfiguration(language, configuration) {
    const languageId = typeof language === 'string' ? language.trim() : '';
    if (!languageId) return noopDisposable();
    const token = {};
    const serialized = serializeLanguageConfiguration(configuration);
    if (typeof bridge.setLanguageConfiguration === 'function') {
      bridge.setLanguageConfiguration(languageId, serialized, token);
    }
    return new Disposable(() => {
      if (typeof bridge.unregisterLanguageConfiguration === 'function') {
        bridge.unregisterLanguageConfiguration(languageId, token);
      }
    });
  },
  setTextDocumentLanguage(document, languageId) {
    if (document) document.languageId = languageId;
    return Promise.resolve(document);
  },
  match(selector, document) {
    return selectorScore(selector, document);
  },
  getLanguages() {
    const ids = new Set(Object.values(LANGUAGE_BY_EXT));
    const contributed =
      typeof bridge.getContributedLanguageIds === 'function'
        ? bridge.getContributedLanguageIds()
        : [];
    for (const id of contributed || []) {
      if (typeof id === 'string' && id) ids.add(id);
    }
    return Promise.resolve(Array.from(ids));
  },
  onDidChangeDiagnostics: onDidChangeDiagnosticsEmitter.event,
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
    get exports() {
      let fresh;
      if (typeof bridge.getExtension === 'function') {
        fresh = bridge.getExtension(id);
      } else if (bridge.getExtensions) {
        const all = bridge.getExtensions();
        fresh = Array.isArray(all)
          ? all.find((ext) => String(ext.id).toLowerCase() === id.toLowerCase())
          : undefined;
      }
      if (fresh && 'exports' in fresh) return fresh.exports;
      return meta.exports;
    },
  };
}

const extensions = {
  getExtension(_id) {
    if (_id === undefined || _id === null) return undefined;
    if (typeof bridge.getExtension === 'function') {
      const direct = bridge.getExtension(String(_id));
      if (direct) return extensionFromMetadata(direct);
    }
    const wanted = String(_id).toLowerCase();
    const all = bridge.getExtensions ? bridge.getExtensions() : [];
    return extensionFromMetadata(all.find((ext) => String(ext.id).toLowerCase() === wanted));
  },
  get all() {
    const all = bridge.getExtensions ? bridge.getExtensions() : [];
    return all.map(extensionFromMetadata).filter(Boolean);
  },
  get allAcrossExtensionHosts() {
    const all = bridge.getExtensions ? bridge.getExtensions() : [];
    return all.map(extensionFromMetadata).filter(Boolean);
  },
  onDidChange: onDidChangeExtensionsEmitter.event,
};

function envInfo() {
  if (typeof bridge.getEnvInfo === 'function') {
    try {
      const info = bridge.getEnvInfo();
      if (info && typeof info === 'object') return info;
    } catch (_err) {
      // fall through to defaults
    }
  }
  return {};
}

function logAuthenticationFailure(message, err) {
  if (typeof bridge.log === 'function') {
    bridge.log(`${message}: ${err && err.stack ? err.stack : err}`);
  }
}

function authenticationScopes(scopeListOrRequest) {
  if (Array.isArray(scopeListOrRequest)) return scopeListOrRequest.slice();
  if (scopeListOrRequest && typeof scopeListOrRequest === 'object') {
    return Array.isArray(scopeListOrRequest.fallbackScopes)
      ? scopeListOrRequest.fallbackScopes.slice()
      : [];
  }
  return [];
}

function authenticationProviderOptions(options) {
  const out = {};
  if (options && typeof options === 'object' && options.account && typeof options.account === 'object') {
    out.account = {
      id: options.account.id === undefined || options.account.id === null ? '' : String(options.account.id),
      label:
        options.account.label === undefined || options.account.label === null
          ? ''
          : String(options.account.label),
    };
  }
  return out;
}

function callAuthenticationProvider(provider, method, args, fallback) {
  if (!provider || typeof provider[method] !== 'function') return Promise.resolve(fallback);
  try {
    return Promise.resolve(provider[method](...args)).catch((err) => {
      logAuthenticationFailure(`authentication provider ${method} failed`, err);
      return fallback;
    });
  } catch (err) {
    logAuthenticationFailure(`authentication provider ${method} failed`, err);
    return Promise.resolve(fallback);
  }
}

const authenticationProviders = new Map();
const onDidChangeAuthenticationSessionsEmitter = new EventEmitter();

const authentication = {
  onDidChangeSessions: onDidChangeAuthenticationSessionsEmitter.event,
  getSession(providerId, scopeListOrRequest, options) {
    const registration = authenticationProviders.get(
      providerId === undefined || providerId === null ? '' : String(providerId)
    );
    if (!registration || !registration.provider) return Promise.resolve(undefined);
    const scopes = authenticationScopes(scopeListOrRequest);
    const providerOptions = authenticationProviderOptions(options);
    return callAuthenticationProvider(
      registration.provider,
      'getSessions',
      [scopes, providerOptions],
      []
    )
      .then((sessions) => {
        const list = Array.isArray(sessions)
          ? sessions.filter((session) => session && typeof session === 'object')
          : [];
        const requestedAccount =
          options && typeof options === 'object' && options.account && typeof options.account === 'object'
            ? options.account
            : null;
        let session;
        if (requestedAccount) {
          const wantedId =
            requestedAccount.id === undefined || requestedAccount.id === null
              ? ''
              : String(requestedAccount.id);
          session = list.find(
            (candidate) =>
              candidate.account &&
              typeof candidate.account === 'object' &&
              String(candidate.account.id === undefined || candidate.account.id === null ? '' : candidate.account.id) ===
                wantedId
          );
        } else if (list.length > 0) {
          session = list[0];
        }
        if (session) return session;
        if (
          options &&
          typeof options === 'object' &&
          (options.createIfNone || options.forceNewSession)
        ) {
          return callAuthenticationProvider(
            registration.provider,
            'createSession',
            [scopes, providerOptions],
            undefined
          ).then((created) => (created && typeof created === 'object' ? created : undefined));
        }
        return undefined;
      })
      .catch(() => undefined);
  },
  getAccounts(providerId) {
    const registration = authenticationProviders.get(
      providerId === undefined || providerId === null ? '' : String(providerId)
    );
    if (!registration || !registration.provider) return Promise.resolve([]);
    return callAuthenticationProvider(registration.provider, 'getSessions', [undefined, {}], [])
      .then((sessions) => {
        if (!Array.isArray(sessions)) return [];
        const seen = new Set();
        const accounts = [];
        for (const session of sessions) {
          if (!session || typeof session !== 'object') continue;
          const account = session.account;
          if (!account || typeof account !== 'object') continue;
          const id = account.id === undefined || account.id === null ? '' : String(account.id);
          const label =
            account.label === undefined || account.label === null ? id : String(account.label);
          const key = id || label;
          if (!key || seen.has(key)) continue;
          seen.add(key);
          accounts.push({ id, label });
        }
        return accounts;
      })
      .catch(() => []);
  },
  createSession(providerId, scopes, options) {
    const registration = authenticationProviders.get(
      providerId === undefined || providerId === null ? '' : String(providerId)
    );
    if (!registration || !registration.provider) return Promise.resolve(undefined);
    const requestedScopes = Array.isArray(scopes) ? scopes.slice() : [];
    return callAuthenticationProvider(
      registration.provider,
      'createSession',
      [requestedScopes, authenticationProviderOptions(options)],
      undefined
    ).then((created) => (created && typeof created === 'object' ? created : undefined));
  },
  removeSession(providerId, sessionId) {
    const registration = authenticationProviders.get(
      providerId === undefined || providerId === null ? '' : String(providerId)
    );
    if (!registration || !registration.provider) return Promise.resolve();
    return callAuthenticationProvider(
      registration.provider,
      'removeSession',
      [sessionId === undefined || sessionId === null ? '' : String(sessionId)],
      undefined
    ).then(() => undefined);
  },
  registerAuthenticationProvider(id, label, provider, options) {
    const key = id === undefined || id === null ? '' : String(id);
    if (!key || !provider || typeof provider !== 'object') {
      return new Disposable(() => {});
    }
    const registration = {
      id: key,
      label:
        label === undefined || label === null || !String(label) ? key : String(label),
      provider,
      options: options && typeof options === 'object' ? { ...options } : {},
    };
    authenticationProviders.set(key, registration);
    let providerSubscription = null;
    try {
      const onDidChange = provider.onDidChangeSessions;
      const listener = (event) => {
        const payload = {
          provider: { id: registration.id, label: registration.label },
        };
        if (event && typeof event === 'object') {
          if (Array.isArray(event.added)) payload.added = event.added;
          if (Array.isArray(event.removed)) payload.removed = event.removed;
          if (Array.isArray(event.changed)) payload.changed = event.changed;
        }
        onDidChangeAuthenticationSessionsEmitter.fire(payload);
      };
      if (typeof onDidChange === 'function') {
        providerSubscription = onDidChange.call(provider, listener);
      } else if (onDidChange && typeof onDidChange.event === 'function') {
        providerSubscription = onDidChange.event.call(onDidChange, listener);
      }
    } catch (err) {
      logAuthenticationFailure('authentication provider change subscription failed', err);
    }
    return new Disposable(() => {
      if (providerSubscription && typeof providerSubscription.dispose === 'function') {
        try {
          providerSubscription.dispose();
        } catch (err) {
          logAuthenticationFailure('authentication provider change disposal failed', err);
        }
      }
      if (authenticationProviders.get(key) === registration) {
        authenticationProviders.delete(key);
      }
    });
  },
};

const dataChannels = new Map();

function getDataChannel(name) {
  const key = String(name === undefined || name === null ? '' : name);
  if (!key) throw new Error('DataChannel name must be a non-empty string');
  let channel = dataChannels.get(key);
  if (channel) return channel;
  const emitter = new EventEmitter();
  channel = {
    name: key,
    onDidReceiveData: emitter.event,
    send(_data) {},
    dispose() {
      emitter.dispose();
      if (dataChannels.get(key) === channel) dataChannels.delete(key);
    },
  };
  dataChannels.set(key, channel);
  return channel;
}

const PowerSystemIdleState = {
  Active: 'active',
  Idle: 'idle',
  Locked: 'locked',
  Unknown: 'unknown',
};
const PowerThermalState = {
  Nominal: 'nominal',
  Fair: 'fair',
  Serious: 'serious',
  Critical: 'critical',
  Unknown: 'unknown',
};
const PowerSaveBlockerType = {
  PreventAppSuspension: 'prevent-app-suspension',
  PreventDisplaySleep: 'prevent-display-sleep',
};
let nextPowerSaveBlockerId = 1;
const envPower = {
  onDidSuspend: new EventEmitter().event,
  onDidResume: new EventEmitter().event,
  onDidChangeOnBatteryPower: new EventEmitter().event,
  onDidChangeThermalState: new EventEmitter().event,
  onDidChangeSpeedLimit: new EventEmitter().event,
  onWillShutdown: new EventEmitter().event,
  onDidLockScreen: new EventEmitter().event,
  onDidUnlockScreen: new EventEmitter().event,
  getSystemIdleState(_idleThreshold) {
    return Promise.resolve(PowerSystemIdleState.Active);
  },
  getSystemIdleTime() {
    return Promise.resolve(0);
  },
  getCurrentThermalState() {
    return Promise.resolve(PowerThermalState.Nominal);
  },
  isOnBatteryPower() {
    return Promise.resolve(false);
  },
  startPowerSaveBlocker(_type) {
    const id = nextPowerSaveBlockerId++;
    const blocker = {
      id,
      isStarted: true,
      dispose() {
        blocker.isStarted = false;
      },
    };
    return Promise.resolve(blocker);
  },
};

const env = {
  appName: 'bucode OSS',
  getDataChannel,
  power: envPower,
  get appRoot() {
    return envInfo().appRoot || '';
  },
  appHost: 'desktop',
  get language() {
    return envInfo().language || 'en';
  },
  get uriScheme() {
    return envInfo().uriScheme || 'bucode';
  },
  remoteName: undefined,
  get machineId() {
    return envInfo().machineId || 'bucode';
  },
  get sessionId() {
    return envInfo().sessionId || 'bucode-exthost';
  },
  isNewAppInstall: false,
  isAppPortable: false,
  get isTelemetryEnabled() {
    return Boolean(envInfo().isTelemetryEnabled);
  },
  onDidChangeTelemetryEnabled: onDidChangeTelemetryEmitter.event,
  get shell() {
    return envInfo().shell || '';
  },
  onDidChangeShell: onDidChangeShellEmitter.event,
  get uiKind() {
    return envInfo().uiKind === UIKind.Web ? UIKind.Web : UIKind.Desktop;
  },
  get logLevel() {
    const info = envInfo();
    return typeof info.logLevel === 'number' ? info.logLevel : envLogLevelValue;
  },
  onDidChangeLogLevel: onDidChangeEnvLogLevelEmitter.event,
  openExternal(target) {
    let uri;
    if (typeof target === 'string') uri = target;
    else if (target && typeof target.toString === 'function') uri = target.toString();
    else uri = String(target);
    if (typeof bridge.openExternal === 'function') {
      return Promise.resolve(bridge.openExternal(uri)).then(
        (ok) => ok !== false,
        () => false
      );
    }
    return Promise.resolve(false);
  },
  asExternalUri(target) {
    if (typeof target === 'string') return Promise.resolve(Uri.parse(target));
    if (target instanceof Uri) return Promise.resolve(target);
    if (target && typeof target === 'object') return Promise.resolve(Uri.from(target));
    return Promise.resolve(target);
  },
  createTelemetryLogger(sender, _options) {
    const enablement = new EventEmitter();
    const call = (method, ...args) => {
      try {
        if (sender && typeof sender[method] === 'function') sender[method](...args);
      } catch (_err) {
        // telemetry must never break extensions
      }
    };
    let disposed = false;
    return {
      onDidChangeEnableStates: enablement.event,
      onDidChangeEnablement: enablement.event,
      get isUsageEnabled() {
        return Boolean(env.isTelemetryEnabled) && !disposed;
      },
      get isErrorsEnabled() {
        return Boolean(env.isTelemetryEnabled) && !disposed;
      },
      logUsage(eventName, data) {
        if (disposed) return;
        call('sendEventData', String(eventName), data || {}, {});
      },
      logError(eventNameOrException, data) {
        if (disposed) return;
        if (typeof eventNameOrException === 'string') {
          call('sendErrorData', eventNameOrException, data || {}, {});
        } else {
          call('sendErrorData', eventNameOrException, data || {}, {});
        }
      },
      dispose() {
        if (disposed) return;
        disposed = true;
        enablement.dispose();
        call('dispose');
      },
    };
  },
  clipboard: {
    readText() {
      if (typeof bridge.clipboardRead === 'function') {
        return Promise.resolve(bridge.clipboardRead()).then((value) =>
          value === undefined || value === null ? '' : String(value)
        );
      }
      return Promise.resolve('');
    },
    writeText(value) {
      const text = value === undefined || value === null ? '' : String(value);
      if (typeof bridge.clipboardWrite === 'function') {
        return Promise.resolve(bridge.clipboardWrite(text)).then(() => undefined);
      }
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

const EndOfLine = { LF: 1, CRLF: 2 };
const IndentAction = { None: 0, Indent: 1, IndentOutdent: 2, Outdent: 3 };
const SyntaxTokenType = { Other: 0, Comment: 1, String: 2, RegEx: 3 };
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
const ColorThemeKind = { Light: 1, Dark: 2, HighContrast: 3, HighContrastLight: 4 };
const QuickPickItemKind = { Separator: -1, Default: 0 };
const TreeItemCollapsibleState = { None: 0, Collapsed: 1, Expanded: 2 };
const LanguageStatusSeverity = { Information: 0, Warning: 1, Error: 2 };
const InputBoxValidationSeverity = { Info: 1, Warning: 2, Error: 3 };
const QuickInputButtons = {
  Back: {
    iconPath: new ThemeIcon('arrow-left'),
    tooltip: 'Back',
  },
};
const TaskRevealKind = { Always: 1, Silent: 2, Never: 3 };
const TaskPanelKind = { Shared: 1, Dedicated: 2, New: 3 };
const TextEditorSelectionChangeKind = { Keyboard: 1, Mouse: 2, Command: 3 };
const TextEditorCursorStyle = {
  Line: 1,
  Block: 2,
  Underline: 3,
  LineThin: 4,
  BlockOutline: 5,
  UnderlineThin: 6,
};
const TextEditorLineNumbersStyle = { Off: 0, On: 1, Relative: 2, Interval: 3 };
const OverviewRulerLane = { Left: 1, Center: 2, Right: 4, Full: 7 };
const DecorationRangeBehavior = { OpenOpen: 0, ClosedClosed: 1, OpenClosed: 2, ClosedOpen: 3 };
const DocumentPasteTriggerKind = { Automatic: 0, PasteAs: 1 };
const TerminalLocation = { Panel: 1, Editor: 2 };
const TerminalShellExecutionCommandLineConfidence = { Low: 0, Medium: 1, High: 2 };
const ExtensionKind = { UI: 1, Workspace: 2 };
const FilePermission = { Readonly: 1 };
const TreeItemCheckboxState = { Unchecked: 0, Checked: 1 };
const EnvironmentVariableMutatorType = { Replace: 1, Append: 2, Prepend: 3 };
const QuickInputButtonLocation = { Title: 1, Inline: 2, Input: 3 };
const TextDocumentChangeReason = { Undo: 1, Redo: 2 };
const TimelineTriggerKind = { Invoke: 1, Automatic: 2 };
const NotebookEditorRevealType = { Default: 0, InCenter: 1, InCenterIfOutsideViewport: 2, AtTop: 3 };
const NotebookCellKind = { Markup: 1, Code: 2 };
const NotebookControllerAffinity = { Default: 1, Preferred: 2 };
const NotebookCellStatusBarAlignment = { Left: 1, Right: 2 };
const DebugConsoleMode = { Separate: 0, MergeWithParent: 1 };
const CommentThreadCollapsibleState = { Collapsed: 0, Expanded: 1 };
const CommentMode = { Editing: 0, Preview: 1 };
const CommentThreadState = { Unresolved: 0, Resolved: 1 };
const ChatEditingSessionActionOutcome = { Accepted: 1, Rejected: 2, Saved: 3 };

const ExcludeSettingOptions = {
  None: 1,
  FilesExclude: 2,
  SearchAndFilesExclude: 3,
};
const RelatedInformationType = {
  SymbolInformation: 1,
  CommandInformation: 2,
  SearchInformation: 3,
  SettingInformation: 4,
};
const SettingsSearchResultKind = {
  EMBEDDED: 1,
  LLM_RANKED: 2,
  CANCELED: 3,
};
const ChatSessionStatus = {
  Failed: 0,
  Completed: 1,
  InProgress: 2,
  NeedsInput: 3,
};
// Proposed/private API enums and lightweight classes. These are not part of
// the stable API but installed extensions reference them; exporting compatible
// shapes prevents `undefined is not a constructor` and `instanceof` throws.
const StandardTokenType = { Other: 0, Comment: 1, String: 2, RegEx: 3 };
const CommentState = { Draft: 0, Published: 1 };
const CommentThreadApplicability = { Current: 0, Outdated: 1 };
const CommentThreadFocus = { Comment: 0, Thread: 1, Reply: 2 };
const ExternalUriOpenerPriority = { Option: 0, Default: 1, Preferred: 2, None: 3 };
const PortAutoForwardAction = { Notify: 1, OpenBrowser: 2, OpenBrowserOnce: 3, Ignore: 4 };
const StructuralDiffClassification = { Header: 1, Implementation: 2 };
const TestResultState = { Queued: 1, Running: 2, Passed: 3, Failed: 4, Skipped: 5, Errored: 6 };
const CandidatePortSource = { None: 0, Auto: 1, Output: 2 };
const RemoteAuthorityResolverErrorCode = {
  Unknown: 0,
  NotAvailable: 1,
  TemporarilyNotAvailable: 2,
  Expected: 3,
};

class PortAttributes {
  constructor(port) {
    this.port = port;
    this.autoForwarded = undefined;
    this.label = undefined;
    this.onAutoForward = undefined;
    this.needsDynamicForwarding = undefined;
    this.protocol = undefined;
    this.host = undefined;
    this.closeable = undefined;
  }
}

class RemoteAuthorityResolverError extends Error {
  constructor(message, code, detail) {
    super(
      message === undefined || message === null
        ? 'Remote authority resolver error'
        : String(message)
    );
    this.name = 'RemoteAuthorityResolverError';
    this.code =
      code === undefined || code === null ? RemoteAuthorityResolverErrorCode.Unknown : code;
    this.detail = detail;
  }
  static isNotAvailable(err) {
    return (
      err instanceof RemoteAuthorityResolverError &&
      err.code === RemoteAuthorityResolverErrorCode.NotAvailable
    );
  }
  static isTemporarilyNotAvailable(err) {
    return (
      err instanceof RemoteAuthorityResolverError &&
      err.code === RemoteAuthorityResolverErrorCode.TemporarilyNotAvailable
    );
  }
  static isExpectedError(err) {
    return (
      err instanceof RemoteAuthorityResolverError &&
      err.code === RemoteAuthorityResolverErrorCode.Expected
    );
  }
}

class ResolvedAuthority {
  constructor(host, port, connectionToken) {
    this.host = host;
    this.port = port;
    this.connectionToken = connectionToken;
  }
}

class ManagedResolvedAuthority {
  constructor(makeConnection, options) {
    this.makeConnection = typeof makeConnection === 'function' ? makeConnection : undefined;
    this.options = options;
  }
}

class DebugVisualization {
  constructor(uri) {
    this.uri = uri;
    this.visualization = undefined;
  }
}

class NotebookRendererScript {
  constructor(uri, requiresMessaging) {
    this.uri = uri;
    this.requiresMessaging = requiresMessaging;
  }
}

class NotebookData {
  constructor(cells) {
    this.cells = Array.isArray(cells) ? cells : [];
    this.metadata = {};
  }
}

class NotebookCellData {
  constructor(kind, value, languageId) {
    this.kind = kind;
    this.value = value === undefined || value === null ? '' : String(value);
    this.languageId = languageId === undefined || languageId === null ? 'plaintext' : String(languageId);
    this.outputs = undefined;
    this.metadata = undefined;
    this.executionSummary = undefined;
  }
}

class NotebookCellOutputItem {
  constructor(data, mime) {
    this.data =
      data instanceof Uint8Array
        ? data
        : data instanceof ArrayBuffer
          ? new Uint8Array(data)
          : data && typeof data === 'object' && data.byteLength !== undefined
            ? new Uint8Array(data.buffer || data)
            : new Uint8Array(data || []);
    this.mime = String(mime === undefined || mime === null ? '' : mime);
  }
  static text(value, mime) {
    const encoded = new TextEncoder().encode(
      value === undefined || value === null ? '' : String(value)
    );
    return new NotebookCellOutputItem(
      encoded,
      mime === undefined || mime === null ? 'text/plain' : String(mime)
    );
  }
  static json(value, mime) {
    const encoded = new TextEncoder().encode(JSON.stringify(value));
    return new NotebookCellOutputItem(
      encoded,
      mime === undefined || mime === null ? 'application/json' : String(mime)
    );
  }
  static stdout(value) {
    return NotebookCellOutputItem.text(value, 'application/vnd.code.notebook.stdout');
  }
  static stderr(value) {
    return NotebookCellOutputItem.text(value, 'application/vnd.code.notebook.stderr');
  }
  static error(value) {
    return NotebookCellOutputItem.json(
      value === undefined || value === null
        ? { name: 'Error', message: 'Unknown error' }
        : value,
      'application/vnd.code.notebook.error'
    );
  }
}

class NotebookCellOutput {
  constructor(items, metadata) {
    this.items = Array.isArray(items) ? items : [];
    this.metadata = metadata;
  }
}

class NotebookCellStatusBarItem {
  constructor(text, alignment) {
    this.text = String(text === undefined || text === null ? '' : text);
    this.alignment =
      typeof alignment === 'number' ? alignment : NotebookCellStatusBarAlignment.Left;
    this.command = undefined;
    this.tooltip = undefined;
    this.priority = undefined;
    this.accessibilityInformation = undefined;
  }
}

class NotebookCell {
  constructor(notebook, index, kind, value, languageId, metadata, outputs, executionSummary) {
    this.notebook = notebook;
    this.index = index;
    this.kind = kind === NotebookCellKind.Markup ? NotebookCellKind.Markup : NotebookCellKind.Code;
    this.metadata = metadata && typeof metadata === 'object' ? metadata : {};
    this.outputs = Array.isArray(outputs) ? outputs : [];
    this.executionSummary = executionSummary;
    const path = (notebook.uri && (notebook.uri.path || notebook.uri.fsPath)) || '/notebook';
    this.document = new TextDocument({
      uri: Uri.from({
        scheme: 'vscode-notebook-cell',
        authority: '',
        path,
        query: '',
        fragment: `cell-${index}`,
      }),
      path: '',
      languageId:
        languageId ||
        (this.kind === NotebookCellKind.Markup ? 'markdown' : 'plaintext'),
      text: value === undefined || value === null ? '' : String(value),
      version: 1,
      isDirty: false,
    });
  }
}

class NotebookDocument {
  constructor(uri, notebookType, cells, metadata, isUntitled) {
    this.uri = uri;
    this.notebookType = String(
      notebookType === undefined || notebookType === null ? '' : notebookType
    );
    this.version = 1;
    this.isDirty = false;
    this.isUntitled = Boolean(isUntitled);
    this.isClosed = false;
    this.metadata = metadata && typeof metadata === 'object' ? metadata : {};
    this._cells = [];
    if (Array.isArray(cells)) {
      for (const cell of cells) {
        if (cell && typeof cell === 'object' && cell.document) {
          cell.index = this._cells.length;
          this._cells.push(cell);
        }
      }
    }
  }
  get cellCount() {
    return this._cells.length;
  }
  cellAt(index) {
    const i = Math.trunc(Number(index) || 0);
    if (i < 0 || i >= this._cells.length) {
      throw new Error(`Illegal notebook cell index: ${index}`);
    }
    return this._cells[i];
  }
  getCells(range) {
    if (!range) return this._cells.slice();
    const start = Math.max(0, Math.min(this._cells.length, Math.trunc(range.start) || 0));
    const end = Math.max(start, Math.min(this._cells.length, Math.trunc(range.end) || 0));
    return this._cells.slice(start, end);
  }
  save() {
    return Promise.resolve(false);
  }
}

function notebookTypeForPath(pathValue) {
  const p = String(pathValue || '').toLowerCase();
  if (p.endsWith('.ipynb')) return 'jupyter-notebook';
  return 'notebook';
}

function ipynbSourceText(source) {
  if (Array.isArray(source)) return source.join('');
  return source === undefined || source === null ? '' : String(source);
}

function parseNotebookOutputs(rawOutputs) {
  if (!Array.isArray(rawOutputs)) return [];
  const outputs = [];
  for (const raw of rawOutputs) {
    if (!raw || typeof raw !== 'object') continue;
    const items = [];
    if (raw.output_type === 'stream') {
      const mime =
        raw.name === 'stderr'
          ? 'application/vnd.code.notebook.stderr'
          : 'application/vnd.code.notebook.stdout';
      items.push(NotebookCellOutputItem.text(ipynbSourceText(raw.text), mime));
    } else if (raw.output_type === 'error') {
      items.push(
        NotebookCellOutputItem.error({
          name: raw.ename === undefined ? 'Error' : String(raw.ename),
          message: raw.evalue === undefined ? '' : String(raw.evalue),
          stack: Array.isArray(raw.traceback) ? raw.traceback.join('\n') : undefined,
        })
      );
    } else if (raw.data && typeof raw.data === 'object') {
      for (const [mime, value] of Object.entries(raw.data)) {
        if (typeof value === 'string') {
          items.push(NotebookCellOutputItem.text(value, mime));
        } else if (Array.isArray(value)) {
          items.push(NotebookCellOutputItem.text(value.join(''), mime));
        }
      }
    }
    if (items.length > 0) {
      outputs.push(
        new NotebookCellOutput(
          items,
          raw.metadata && typeof raw.metadata === 'object' ? raw.metadata : undefined
        )
      );
    }
  }
  return outputs;
}

function createNotebookDocumentFromData(uri, notebookType, content, isUntitled) {
  const data = content && typeof content === 'object' ? content : {};
  const metadata = data.metadata && typeof data.metadata === 'object' ? data.metadata : {};
  const doc = new NotebookDocument(uri, notebookType, [], metadata, isUntitled);
  const rawCells = Array.isArray(data.cells) ? data.cells : [];
  doc._cells = rawCells.map((raw, index) => {
    const cell = raw && typeof raw === 'object' ? raw : {};
    const kind =
      cell.kind === NotebookCellKind.Markup ? NotebookCellKind.Markup : NotebookCellKind.Code;
    const languageId =
      typeof cell.languageId === 'string' && cell.languageId
        ? cell.languageId
        : kind === NotebookCellKind.Markup
          ? 'markdown'
          : 'plaintext';
    const value = cell.value === undefined || cell.value === null ? '' : String(cell.value);
    return new NotebookCell(
      doc,
      index,
      kind,
      value,
      languageId,
      cell.metadata,
      cell.outputs || [],
      cell.executionSummary
    );
  });
  return doc;
}

function parseNotebookFile(uri, text) {
  const notebookType = notebookTypeForPath(uri.path || uri.toString());
  let parsed = null;
  try {
    parsed = JSON.parse(text);
  } catch (_err) {
    parsed = null;
  }
  if (!parsed || typeof parsed !== 'object') {
    return createNotebookDocumentFromData(uri, notebookType, undefined, false);
  }
  const metadata = parsed.metadata && typeof parsed.metadata === 'object' ? parsed.metadata : {};
  const kernelLanguage =
    metadata.kernelspec && typeof metadata.kernelspec.language === 'string'
      ? metadata.kernelspec.language
      : metadata.language_info && typeof metadata.language_info.name === 'string'
        ? metadata.language_info.name
        : 'python';
  const rawCells = Array.isArray(parsed.cells) ? parsed.cells : [];
  const cells = rawCells.map((raw) => {
    const cell = raw && typeof raw === 'object' ? raw : {};
    const isMarkup = cell.cell_type === 'markdown' || cell.cell_type === 'raw';
    const kind = isMarkup ? NotebookCellKind.Markup : NotebookCellKind.Code;
    const languageId = isMarkup
      ? 'markdown'
      : typeof cell.language === 'string' && cell.language
        ? cell.language
        : kernelLanguage;
    return {
      kind,
      value: ipynbSourceText(cell.source),
      languageId,
      metadata: cell.metadata && typeof cell.metadata === 'object' ? cell.metadata : {},
      outputs: parseNotebookOutputs(cell.outputs),
    };
  });
  return createNotebookDocumentFromData(uri, notebookType, { cells, metadata }, false);
}

class NotebookRange {
  constructor(start, end) {
    this.start = Math.max(0, Math.trunc(Number(start) || 0));
    this.end = Math.max(this.start, Math.trunc(Number(end) || 0));
  }
  get isEmpty() {
    return this.start === this.end;
  }
  with(change) {
    const start = change && change.start !== undefined ? change.start : this.start;
    const end = change && change.end !== undefined ? change.end : this.end;
    return new NotebookRange(start, end);
  }
}

class NotebookEdit {
  constructor(range, newCells, newNotebookMetadata) {
    this.range = range instanceof NotebookRange ? range : new NotebookRange(range && range.start, range && range.end);
    this.newCells = Array.isArray(newCells) ? newCells : [];
    if (newNotebookMetadata !== undefined) this.newNotebookMetadata = newNotebookMetadata;
  }
  static replaceCells(range, newCells) {
    return new NotebookEdit(range, newCells);
  }
  static insertCells(index, newCells) {
    return new NotebookEdit(new NotebookRange(index, index), newCells);
  }
  static deleteCells(range) {
    return new NotebookEdit(range, []);
  }
  static updateCellMetadata(index, newCellMetadata) {
    const edit = new NotebookEdit(new NotebookRange(index, index + 1), []);
    edit.newCellMetadata = newCellMetadata;
    return edit;
  }
  static updateNotebookMetadata(newNotebookMetadata) {
    const edit = new NotebookEdit(new NotebookRange(0, 0), []);
    edit.newNotebookMetadata = newNotebookMetadata;
    return edit;
  }
}

class TextSearchMatch2 {
  constructor(uri, ranges, previewText, previewTextRanges) {
    this.uri = uri;
    this.ranges = Array.isArray(ranges) ? ranges : [];
    this.previewText = typeof previewText === 'string' ? previewText : '';
    this.previewTextRanges = Array.isArray(previewTextRanges) ? previewTextRanges : undefined;
  }
}

class TextSearchContext2 {
  constructor(uri, text, lineNumber) {
    this.uri = uri;
    this.text = typeof text === 'string' ? text : '';
    this.lineNumber = Number(lineNumber) || 0;
  }
}

class AISearchKeyword {
  constructor(keyword) {
    this.keyword = keyword && typeof keyword === 'object' ? keyword : {};
  }
}

class ChatSessionChangedFile2 {
  constructor(uri, originalUri, modifiedUri, insertions, deletions) {
    this.uri = uri;
    this.originalUri = originalUri;
    this.modifiedUri = modifiedUri;
    this.insertions = Number(insertions) || 0;
    this.deletions = Number(deletions) || 0;
  }
}

function createNotebookCellExecutionImpl(cell) {
  const tokenSource = new CancellationTokenSource();
  return {
    cell,
    token: tokenSource.token,
    executionOrder: undefined,
    start() {},
    end() {
      try {
        tokenSource.cancel();
      } catch (_err) {
        // ignore cancellation failures
      }
    },
    clearOutput() {
      return Promise.resolve();
    },
    replaceOutput() {
      return Promise.resolve();
    },
    appendOutput() {
      return Promise.resolve();
    },
    replaceOutputItems() {
      return Promise.resolve();
    },
    appendOutputItems() {
      return Promise.resolve();
    },
  };
}

function createNotebookControllerImpl(id, notebookType, label, handler) {
  const selectedEmitter = new EventEmitter();
  const controller = {
    id: String(id === undefined || id === null ? '' : id),
    notebookType: String(notebookType === undefined || notebookType === null ? '' : notebookType),
    label: String(label === undefined || label === null ? '' : label),
    description: undefined,
    detail: undefined,
    supportedLanguages: undefined,
    supportsExecutionOrder: false,
    executeHandler: typeof handler === 'function' ? handler : () => {},
    interruptHandler: undefined,
    onDidChangeSelectedNotebooks: selectedEmitter.event,
    createNotebookCellExecution(cell) {
      return createNotebookCellExecutionImpl(cell);
    },
    updateNotebookAffinity() {},
    dispose() {
      selectedEmitter.dispose();
    },
  };
  return controller;
}

const notebooks = {
  createNotebookController(id, notebookType, label, handler, _rendererScripts) {
    return createNotebookControllerImpl(id, notebookType, label, handler);
  },
  createNotebookControllerDetectionTask(_notebookType) {
    return new Disposable(() => {});
  },
  registerNotebookCellStatusBarItemProvider(notebookType, provider) {
    const id = String(notebookType === undefined || notebookType === null ? '' : notebookType).trim();
    if (!id) throw new Error('notebook type must be a non-empty string');
    if (!provider || typeof provider !== 'object') {
      throw new Error('notebook cell status bar item provider must be an object');
    }
    const token = {};
    notebookCellStatusBarProviders.set(id, { provider, token });
    return new Disposable(() => {
      const current = notebookCellStatusBarProviders.get(id);
      if (current && current.token === token) notebookCellStatusBarProviders.delete(id);
    });
  },
  createRendererMessaging(_rendererId) {
    const emitter = new EventEmitter();
    return {
      onDidReceiveMessage: emitter.event,
      postMessage(_message, _editor) {
        return Promise.resolve(false);
      },
    };
  },
  registerKernelSourceActionProvider(_notebookType, _provider) {
    return new Disposable(() => {});
  },
  onDidChangeNotebookCellExecutionState: new EventEmitter().event,
};

const commentControllers = new Map();

function createCommentThread(controller, uri, range, comments) {
  const owner = uriFromUnknown(uri);
  const thread = {
    uri: owner,
    range,
    _comments: Array.isArray(comments) ? comments.slice() : [],
    get comments() {
      return this._comments;
    },
    set comments(value) {
      this._comments = Array.isArray(value) ? value.slice() : [];
    },
    collapsibleState: CommentThreadCollapsibleState.Collapsed,
    canReply: true,
    contextValue: undefined,
    label: undefined,
    state: undefined,
    _disposed: false,
    reveal(_options) {
      if (controller) controller.activeCommentThread = thread;
    },
    hide() {},
    dispose() {
      if (thread._disposed) return;
      thread._disposed = true;
      if (controller && controller.activeCommentThread === thread) {
        controller.activeCommentThread = undefined;
      }
      if (controller) {
        const index = controller._threads.indexOf(thread);
        if (index >= 0) controller._threads.splice(index, 1);
      }
    },
  };
  if (controller) controller._threads.push(thread);
  return thread;
}

const comments = {
  createCommentController(id, label) {
    const key = String(id === undefined || id === null ? '' : id).trim();
    if (!key) throw new Error('comment controller id must be a non-empty string');
    if (commentControllers.has(key)) {
      throw new Error(`Comment controller '${key}' already exists`);
    }
    const controller = {
      id: key,
      label: String(label === undefined || label === null ? '' : label),
      options: undefined,
      commentingRangeProvider: undefined,
      reactionHandler: undefined,
      activeCommentThread: undefined,
      _threads: [],
      createCommentThread(uri, range, threadComments) {
        return createCommentThread(controller, uri, range, threadComments);
      },
      dispose() {
        for (const thread of controller._threads.slice()) thread.dispose();
        controller._threads.length = 0;
        controller.activeCommentThread = undefined;
        if (commentControllers.get(key) === controller) commentControllers.delete(key);
      },
    };
    commentControllers.set(key, controller);
    return controller;
  },
};

const relatedInformationProviders = new Map();
const settingsSearchProviders = new Set();

const ai = {
  registerRelatedInformationProvider(type, provider) {
    if (!provider || typeof provider !== 'object') {
      throw new Error('related information provider must be an object');
    }
    const token = {};
    const key = String(type);
    const list = relatedInformationProviders.get(key) || [];
    list.push({ provider, token });
    relatedInformationProviders.set(key, list);
    return new Disposable(() => {
      const current = relatedInformationProviders.get(key) || [];
      const next = current.filter((entry) => entry.token !== token);
      if (next.length > 0) relatedInformationProviders.set(key, next);
      else relatedInformationProviders.delete(key);
    });
  },
  registerSettingsSearchProvider(provider) {
    if (!provider || typeof provider !== 'object') {
      throw new Error('settings search provider must be an object');
    }
    settingsSearchProviders.add(provider);
    return new Disposable(() => {
      settingsSearchProviders.delete(provider);
    });
  },
  async getRelatedInformation(_query, _type) {
    return [];
  },
};

// ---------------------------------------------------------------------------
// Lazily loaded API feature modules
// ---------------------------------------------------------------------------

let debugShimCache = null;
function loadDebugShim() {
  if (!debugShimCache) {
    debugShimCache = require('./vscode-shim-debug.js')({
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
    });
  }
  return debugShimCache;
}

let lmShimCache = null;
function loadLmShim() {
  if (!lmShimCache) {
    lmShimCache = require('./vscode-shim-lm.js')({
      bridge,
      CancellationError,
      CancellationTokenSource,
      Disposable,
      EventEmitter,
      MarkdownString,
      Uri,
    });
  }
  return lmShimCache;
}

// ---------------------------------------------------------------------------
// Module exports
// ---------------------------------------------------------------------------

const api = {
  version: '1.151.0',
  commands,
  window,
  workspace,
  languages,
  extensions,
  tasks,
  tests,
  env,
  authentication,
  comments,
  notebooks,
  ai,
  NotebookData,
  NotebookCellData,
  NotebookCell,
  NotebookCellOutputItem,
  NotebookCellOutput,
  NotebookCellStatusBarItem,
  NotebookDocument,
  NotebookRange,
  NotebookEdit,
  TextSearchMatch2,
  TextSearchContext2,
  AISearchKeyword,
  ChatSessionChangedFile2,
  ExcludeSettingOptions,
  RelatedInformationType,
  SettingsSearchResultKind,
  ChatSessionStatus,
  PowerSystemIdleState,
  PowerThermalState,
  PowerSaveBlockerType,
  DebugAdapterExecutable,
  DebugAdapterServer,
  Disposable,
  EventEmitter,
  Position,
  Range,
  Selection,
  Location,
  Uri,
  TextEdit,
  WorkspaceEdit,
  SnippetString,
  TextDocument,
  TextLine,
  TextEditor,
  TextEditorEdit,
  Terminal,
  TerminalExitReason,
  TabInputText,
  TabInputTextDiff,
  TabInputCustom,
  TabInputWebview,
  TabInputNotebook,
  TabInputNotebookDiff,
  TabInputTerminal,
  TabInputInteractiveWindow,
  TabInputTextMerge,
  TabInputTextMultiDiff,
  MarkdownString,
  SnippetString,
  CompletionItem,
  CompletionList,
  CompletionItemKind,
  CompletionItemTag,
  CompletionTriggerKind,
  InsertTextRules,
  InlineCompletionItem,
  InlineCompletionList,
  InlineCompletionTriggerKind,
  Hover,
  DocumentSymbol,
  SymbolInformation,
  SymbolKind,
  SymbolTag,
  CodeAction,
  CodeActionKind,
  CodeActionTriggerKind,
  Command,
  RelativePattern,
  FileSystemError,
  ThemeIcon,
  ThemeColor,
  DocumentHighlight,
  DocumentHighlightKind,
  FoldingRange,
  FoldingRangeKind,
  SelectionRange,
  InlayHint,
  InlayHintKind,
  DocumentLink,
  CodeLens,
  Color,
  ColorInformation,
  ColorPresentation,
  InlayHintLabelPart,
  SemanticTokensLegend,
  SemanticTokens,
  SemanticTokensEdit,
  SemanticTokensEdits,
  SemanticTokensBuilder,
  InlineValueText,
  InlineValueVariableLookup,
  InlineValueEvaluatableExpression,
  SnippetTextEdit,
  DataTransferItem,
  DataTransfer,
  LinkedEditingRanges,
  CallHierarchyIncomingCall,
  CallHierarchyOutgoingCall,
  SignatureHelpTriggerKind,
  ParameterInformation,
  SignatureInformation,
  SignatureHelp,
  CallHierarchyItem,
  TypeHierarchyItem,
  TelemetryTrustedValue,
  DocumentDropOrPasteEditKind,
  DocumentDropEdit,
  DocumentPasteEdit,
  ShellQuotedString,
  ShellExecution,
  ProcessExecution,
  CustomExecution,
  Task,
  TaskGroup,
  TaskScope,
  tasks,
  ShellQuoting,
  TerminalProfile,
  DebugAdapterExecutable,
  DebugAdapterServer,
  DebugAdapterInlineImplementation,
  LogLevel,
  SemanticTokens,
  SemanticTokensBuilder,
  SemanticTokensLegend,
  SignatureHelpTriggerKind,
  InlayHintLabelPart,
  CodeLens,
  TaskExecution,
  TaskRevealKind,
  TaskPanelKind,
  TaskGroup,
  TreeItem,
  TreeItemCollapsibleState,
  TestController,
  TestItem,
  TestItemCollection,
  TestRunProfile,
  TestRunProfileKind,
  TestRunRequest,
  TestRun,
  TestMessage,
  TestTag,
  TestCoverageCount,
  StatementCoverage,
  BranchCoverage,
  DeclarationCoverage,
  FileCoverage,
  Diagnostic,
  DiagnosticRelatedInformation,
  CancellationError,
  CancellationTokenSource,
  StatusBarAlignment,
  ViewColumn,
  EndOfLine,
  IndentAction,
  SyntaxTokenType,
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
  StandardTokenType,
  CommentState,
  CommentThreadApplicability,
  CommentThreadFocus,
  ExternalUriOpenerPriority,
  PortAutoForwardAction,
  PortAttributes,
  RemoteAuthorityResolverError,
  RemoteAuthorityResolverErrorCode,
  ResolvedAuthority,
  ManagedResolvedAuthority,
  StructuralDiffClassification,
  TestResultState,
  CandidatePortSource,
  DebugVisualization,
  NotebookRendererScript,
  QuickPickItemKind,
  LanguageStatusSeverity,
  InputBoxValidationSeverity,
  QuickInputButtons,
  TextEditorSelectionChangeKind,
  TextEditorCursorStyle,
  TextEditorLineNumbersStyle,
  OverviewRulerLane,
  DecorationRangeBehavior,
  DocumentPasteTriggerKind,
  TerminalLocation,
  TerminalShellExecutionCommandLineConfidence,
  ExtensionKind,
  FilePermission,
  TreeItemCheckboxState,
  EnvironmentVariableMutatorType,
  QuickInputButtonLocation,
  TextDocumentChangeReason,
  TimelineTriggerKind,
  NotebookEditorRevealType,
  NotebookCellKind,
  NotebookControllerAffinity,
  NotebookCellStatusBarAlignment,
  DebugConsoleMode,
  CommentThreadCollapsibleState,
  CommentMode,
  CommentThreadState,
  ChatEditingSessionActionOutcome,
  l10n,
};

const lazyDebugApiExports = [
  'debug',
  'DebugSession',
  'DebugConsole',
  'DebugThread',
  'DebugStackFrame',
  'DebugConfigurationProviderTriggerKind',
  'Breakpoint',
  'SourceBreakpoint',
  'FunctionBreakpoint',
];

const lazyLmApiExports = [
  'lm',
  'chat',
  'ChatLocation',
  'ChatResultFeedbackKind',
  'ChatErrorLevel',
  'ChatQuestion',
  'ChatQuestionType',
  'ChatReferenceBinaryData',
  'ChatReferenceDiagnostic',
  'ChatRequestEditedFileEventKind',
  'ChatRequestEditorData',
  'ChatRequestNotebookData',
  'ChatRequestTurn',
  'ChatRequestTurn2',
  'ChatResponseTurn',
  'ChatResponseTurn2',
  'ChatToolInvocationPart',
  'ChatResponseClearToPreviousToolInvocationReason',
  'ChatResponseReferencePartStatusKind',
  'ChatResponseMarkdownPart',
  'ChatResponseMarkdownWithVulnerabilitiesPart',
  'ChatResponseFileTreePart',
  'ChatResponseAnchorPart',
  'ChatResponseProgressPart',
  'ChatResponseProgressPart2',
  'ChatResponseThinkingProgressPart',
  'ChatResponseReferencePart',
  'ChatResponseReferencePart2',
  'ChatResponseCodeCitationPart',
  'ChatResponseCodeblockUriPart',
  'ChatResponseWarningPart',
  'ChatResponseInfoPart',
  'ChatResponseTextEditPart',
  'ChatResponseNotebookEditPart',
  'ChatResponseWorkspaceEditPart',
  'ChatResponseConfirmationPart',
  'ChatResponseQuestionCarouselPart',
  'ChatResponseMovePart',
  'ChatResponseExtensionsPart',
  'ChatResponseExternalEditPart',
  'ChatResponsePullRequestPart',
  'ChatResponseMultiDiffPart',
  'ChatResponseAutoModeResolutionPart',
  'ChatResponseVoiceProgressPart',
  'ChatResponseCommandButtonPart',
  'LanguageModelChatMessage',
  'LanguageModelChatMessageRole',
  'LanguageModelChatToolMode',
  'LanguageModelError',
  'LanguageModelTextPart',
  'LanguageModelTextPart2',
  'LanguageModelToolCallPart',
  'LanguageModelToolResultPart',
  'LanguageModelToolResultPart2',
  'LanguageModelPromptTsxPart',
  'LanguageModelToolResult',
  'LanguageModelToolResult2',
  'ExtendedLanguageModelToolResult',
  'LanguageModelDataPart',
  'LanguageModelDataPart2',
  'LanguageModelPartAudience',
  'LanguageModelThinkingPart',
  'LanguageModelToolExtensionSource',
  'LanguageModelToolMCPSource',
  'McpToolInvocationContentData',
  'McpToolAvailability',
  'NewSymbolName',
  'NewSymbolNameTag',
  'NewSymbolNameTriggerKind',
  'McpStdioServerDefinition',
  'McpHttpServerDefinition',
];

function defineLazyApiExport(name, loadShim) {
  Object.defineProperty(api, name, {
    enumerable: true,
    configurable: true,
    get() {
      const value = loadShim()[name];
      Object.defineProperty(api, name, {
        value,
        writable: true,
        enumerable: true,
        configurable: true,
      });
      return value;
    },
  });
}

for (const name of lazyDebugApiExports) defineLazyApiExport(name, loadDebugShim);
for (const name of lazyLmApiExports) defineLazyApiExport(name, loadLmShim);

function isValidPositionLike(value) {
  if (!value || typeof value !== 'object') return false;
  const line = Number(value.line);
  const character = Number(value.character);
  return Number.isFinite(line) && Number.isFinite(character) && line >= 0 && character >= 0;
}

function chatRequestEditorData(editorContext) {
  if (!editorContext || typeof editorContext !== 'object' || Array.isArray(editorContext)) {
    return undefined;
  }
  if (typeof editorContext.path !== 'string' || !editorContext.path) return undefined;
  try {
    const version = Number(editorContext.version);
    const snapshot = {
      path: editorContext.path,
      languageId:
        typeof editorContext.languageId === 'string' && editorContext.languageId
          ? editorContext.languageId
          : 'plaintext',
      version: Number.isFinite(version) ? version : 1,
      text: typeof editorContext.text === 'string' ? editorContext.text : '',
    };
    const doc = documentFromSnapshot(snapshot);
    if (!doc) return undefined;

    let selection;
    try {
      selection = selectionFromSnapshot(editorContext.selection);
    } catch (_err) {
      selection = undefined;
    }
    if (
      !selection ||
      !Number.isFinite(selection.anchor.line) ||
      !Number.isFinite(selection.anchor.character) ||
      !Number.isFinite(selection.active.line) ||
      !Number.isFinite(selection.active.character)
    ) {
      selection = new Selection(0, 0, 0, 0);
    }

    let wholeRange;
    const rawWholeRange = editorContext.wholeRange;
    if (
      rawWholeRange &&
      typeof rawWholeRange === 'object' &&
      !Array.isArray(rawWholeRange) &&
      isValidPositionLike(rawWholeRange.start) &&
      isValidPositionLike(rawWholeRange.end)
    ) {
      try {
        wholeRange = asRange(rawWholeRange);
      } catch (_err) {
        wholeRange = undefined;
      }
    }
    if (!wholeRange) {
      let lastLine = 0;
      let lastCharacter = 0;
      try {
        lastLine = Math.max(0, doc.lineCount - 1);
        lastCharacter = doc.lineAt(lastLine).text.length;
      } catch (_err) {
        lastLine = 0;
        lastCharacter = 0;
      }
      wholeRange = new Range(0, 0, lastLine, lastCharacter);
    }

    const ChatRequestEditorData = loadLmShim().ChatRequestEditorData;
    return new ChatRequestEditorData(doc, selection, wholeRange);
  } catch (_err) {
    return undefined;
  }
}

Object.defineProperty(api, '__fireFileSystemWatcherEvent', {
  value: fireFileSystemWatcherEvent,
  enumerable: false,
});

Object.defineProperty(api, '__createWebviewView', {
  value: createWebviewViewApi,
  enumerable: false,
});

Object.defineProperty(api, '__disposeWebviewView', {
  value: disposeWebviewViewApi,
  enumerable: false,
});

Object.defineProperty(api, '__chatRequestEditorData', {
  value: chatRequestEditorData,
  enumerable: false,
});

module.exports = api;
