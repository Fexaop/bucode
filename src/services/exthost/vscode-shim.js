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

class DocumentDropEdit {
  constructor(insertText) {
    this.insertText = insertText;
    this.title = undefined;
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
    if (typeof commandLineOrCommand === 'string') {
      if (Array.isArray(argsOrOptions) || typeof argsOrOptions === 'string') {
        this.command = commandLineOrCommand;
        this.args = Array.isArray(argsOrOptions)
          ? argsOrOptions.map((arg) => (arg && typeof arg === 'object' && arg.value !== undefined ? String(arg.value) : String(arg)))
          : [String(argsOrOptions)];
        this.options = options && typeof options === 'object' ? options : {};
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
  static setEndOfLine(eol) {
    const edit = new TextEdit(new Range(0, 0, 0, 0), '');
    edit.newEol = eol;
    return edit;
  }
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
    this._fileOps.push({
      kind: 'create',
      path: pathOfUriOrPath(uri),
      overwrite: !!opts.overwrite,
      ignoreIfExists: !!opts.ignoreIfExists,
    });
  }
  deleteFile(uri, options) {
    const opts = options && typeof options === 'object' ? options : {};
    this._fileOps.push({
      kind: 'delete',
      path: pathOfUriOrPath(uri),
      recursive: !!opts.recursive,
      ignoreIfNotExists: !!opts.ignoreIfNotExists,
    });
  }
  renameFile(oldUri, newUri, options) {
    const opts = options && typeof options === 'object' ? options : {};
    this._fileOps.push({
      kind: 'rename',
      oldPath: pathOfUriOrPath(oldUri),
      newPath: pathOfUriOrPath(newUri),
      overwrite: !!opts.overwrite,
    });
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

function textPositionAtOffset(text, offset) {
  const source = String(text === undefined || text === null ? '' : text);
  const lines = computeLines(source);
  const clamped = Math.max(0, Math.min(Math.trunc(Number(offset) || 0), source.length));
  let lo = 0;
  let hi = lines.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (lines[mid].start <= clamped) lo = mid;
    else hi = mid - 1;
  }
  const info = lines[lo];
  return new Position(lo, Math.min(clamped - info.start, info.text.length));
}

function textOffsetAtPosition(text, position) {
  const source = String(text === undefined || text === null ? '' : text);
  const lines = computeLines(source);
  const line = Math.max(0, Math.min(Math.trunc(Number(position && position.line) || 0), lines.length - 1));
  const info = lines[line];
  const character = Math.max(0, Math.min(Math.trunc(Number(position && position.character) || 0), info.text.length));
  return info.start + character;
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
  return [
    {
      range: new Range(
        textPositionAtOffset(oldText, removedStart),
        textPositionAtOffset(oldText, removedEnd)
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
  constructor(snapshot) {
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
    if (typeof snapshot.eol === 'number') this.eol = snapshot.eol;
    else this.eol = this._text.includes('\r\n') ? 1 : 2; // CRLF when present, otherwise LF.
    this.encoding = typeof snapshot.encoding === 'string' && snapshot.encoding ? snapshot.encoding : 'utf8';
    this._linesCache = null;
  }
  _lineInfo() {
    if (this._linesCache === null) this._linesCache = computeLines(this._text);
    return this._linesCache;
  }
  get lineCount() {
    return this._lineInfo().length;
  }
  lineAt(lineOrPosition) {
    const line = typeof lineOrPosition === 'number' ? lineOrPosition : lineOrPosition.line;
    const lines = this._lineInfo();
    if (!Number.isInteger(line) || line < 0 || line >= lines.length) {
      throw new Error(`Illegal value for line: ${line}`);
    }
    return new TextLine(line, lines[line], line === lines.length - 1);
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
    const lines = this._lineInfo();
    if (p.line >= lines.length) return this._text.length;
    const info = lines[p.line];
    const character = Math.max(0, Math.min(p.character, info.text.length));
    return info.start + character;
  }
  positionAt(offset) {
    const clamped = Math.max(0, Math.min(Math.trunc(offset), this._text.length));
    const lines = this._lineInfo();
    let lo = 0;
    let hi = lines.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (lines[mid].start <= clamped) lo = mid;
      else hi = mid - 1;
    }
    const info = lines[lo];
    return new Position(lo, Math.min(clamped - info.start, info.text.length));
  }
  validatePosition(position) {
    const p = asPosition(position);
    const lines = this._lineInfo();
    if (p.line >= lines.length) {
      const last = lines.length - 1;
      return new Position(last, lines[last].text.length);
    }
    const info = lines[p.line];
    return new Position(p.line, Math.min(p.character, info.text.length));
  }
  validateRange(range) {
    const r = asRange(range);
    return new Range(this.validatePosition(r.start), this.validatePosition(r.end));
  }
  save() {
    if (typeof bridge.saveDocument !== 'function') return Promise.resolve(false);
    return Promise.resolve(bridge.saveDocument(this.fileName)).then((ok) => ok === true);
  }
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

function documentCacheKey(snapshot) {
  return `${documentSnapshotBase(snapshot)}\u0000${snapshot.languageId || ''}\u0000${snapshot.version || 0}\u0000${
    snapshot.text === undefined || snapshot.text === null ? '' : snapshot.text
  }`;
}

const documentCache = new Map();

function documentFromSnapshot(snapshot) {
  if (!snapshot) return undefined;
  const hasPath = snapshot.path !== undefined && snapshot.path !== null && snapshot.path !== '';
  const hasUri = snapshot.uri && typeof snapshot.uri === 'object' && typeof snapshot.uri.scheme === 'string';
  if (!hasPath && !hasUri) return undefined;
  const key = documentCacheKey(snapshot);
  const hit = documentCache.get(key);
  if (hit) return hit;
  // Drop the previous cached entry for this document.
  const base = documentSnapshotBase(snapshot);
  for (const cachedKey of documentCache.keys()) {
    if (cachedKey.startsWith(`${base}\u0000`)) documentCache.delete(cachedKey);
  }
  const doc = new TextDocument(snapshot);
  documentCache.set(key, doc);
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
  if (cachedActiveKey === key && cachedEditor) {
    cachedEditor._applySnapshotSelection(snapshot);
    return cachedEditor;
  }
  const doc = documentFromSnapshot(snapshot);
  if (!doc) return undefined;
  cachedActiveKey = key;
  cachedEditor = new TextEditor(doc, snapshot);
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
const onDidChangeActiveColorThemeEmitter = new EventEmitter();
const onDidChangeWindowStateEmitter = new EventEmitter();
const onDidChangeEnvLogLevelEmitter = new EventEmitter();
const onDidChangeTelemetryEmitter = new EventEmitter();
const onDidChangeShellEmitter = new EventEmitter();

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

// ---------------------------------------------------------------------------
// Debugging API (`vscode.debug`)
// ---------------------------------------------------------------------------
// Scope: sessions are owned by bucode's core DAP debugger. Source breakpoints
// are mirrored to the core BreakpointStore and sent to the adapter via
// `setBreakpoints`, with `condition`, `hitCondition` and `logMessage`
// forwarded. Function breakpoints are mirrored to the core function-breakpoint
// store and sent via `setFunctionBreakpoints`; verification state flows back
// from the adapter snapshot.

const onDidStartDebugSessionEmitter = new EventEmitter();
const onDidTerminateDebugSessionEmitter = new EventEmitter();
const onDidChangeActiveDebugSessionEmitter = new EventEmitter();
const onDidReceiveDebugSessionCustomEventEmitter = new EventEmitter();
const onDidChangeBreakpointsEmitter = new EventEmitter();
const onDidChangeDiagnosticsEmitter = new EventEmitter();

let activeDebugSession = undefined;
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
      : activeDebugSession;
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
    onDidChangeActiveDebugSessionEmitter.fire(undefined);
    onDidTerminateDebugSessionEmitter.fire(previous);
  }
  if (nextSession) {
    if (!previous || nextSession.id !== previous.id) {
      activeDebugSession = nextSession;
      activeDebugConsole = new DebugConsole(nextSession.id);
      createDebugSessionTrackers(nextSession);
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
  get breakpoints() {
    return Array.from(debugBreakpoints.values());
  },
  onDidChangeActiveDebugSession: onDidChangeActiveDebugSessionEmitter.event,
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
  addBreakpoints(breakpoints) {
    debugAddBreakpoints(breakpoints);
  },
  removeBreakpoints(breakpoints) {
    debugRemoveBreakpoints(breakpoints);
  },
};

bridge.dispatch = {
  debugState(activeSession, breakpoints) {
    applyDebugState(activeSession, breakpoints);
  },
  debugBreakpoints(breakpoints) {
    applyDebugBreakpoints(breakpoints);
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
  activeEditorChanged(snapshot) {
    cachedActiveKey = null;
    cachedEditor = null;
    const editor = snapshot ? activeEditor() : undefined;
    onDidChangeActiveTextEditorEmitter.fire(editor);
    onDidChangeVisibleTextEditorsEmitter.fire(editor ? [editor] : []);
  },
  selectionChanged(snapshot) {
    cachedActiveKey = null;
    cachedEditor = null;
    const editor = activeEditor();
    if (!editor) return;
    if (snapshot) editor._applySnapshotSelection(snapshot);
    onDidChangeTextEditorSelectionEmitter.fire({
      textEditor: editor,
      kind: 1,
      selections: editor.selections,
    });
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
    if (!snapshot) return;
    const base = documentSnapshotBase(snapshot);
    let previousText;
    let previousDoc;
    for (const [cachedKey, cachedDoc] of documentCache) {
      if (cachedKey.startsWith(`${base}\u0000`)) {
        previousDoc = cachedDoc;
        previousText = cachedDoc._text;
      }
    }
    const doc = documentFromSnapshot(snapshot);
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
    } else if (previousText !== undefined && previousText !== doc._text) {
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
    const key = documentCacheKey(snapshot);
    const base = documentSnapshotBase(snapshot);
    const doc = documentCache.get(key) || documentFromSnapshot(snapshot);
    if (cachedActiveKey && cachedActiveKey.startsWith(`${base}\u0000`)) {
      cachedActiveKey = null;
      cachedEditor = null;
    }
    if (doc) doc.isClosed = true;
    try {
      if (doc) onDidCloseTextDocumentEmitter.fire(doc);
    } finally {
      for (const cachedKey of documentCache.keys()) {
        if (cachedKey.startsWith(`${base}\u0000`)) documentCache.delete(cachedKey);
      }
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

function copySafeConfigEntries(target, source) {
  if (!source || typeof source !== 'object' || Array.isArray(source)) return target;
  for (const [key, value] of Object.entries(source)) {
    if (isUnsafeConfigKey(key)) continue;
    target[key] = value;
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

function languageSettingsFor(settings, languageId) {
  if (!languageId || !settings || typeof settings !== 'object') return null;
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
  return found ? merged : null;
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
    if (
      !Object.prototype.hasOwnProperty.call(current, part) ||
      !current[part] ||
      typeof current[part] !== 'object' ||
      Array.isArray(current[part])
    ) {
      current[part] = {};
    }
    current = current[part];
  }
  current[parts[parts.length - 1]] = value;
  return true;
}

function collectConfigSection(settings, prefix) {
  if (!prefix) return { found: true, value: settings };
  const out = {};
  let found = false;
  const direct = lookupSetting(settings, prefix);
  if (direct.found) {
    if (direct.value && typeof direct.value === 'object' && !Array.isArray(direct.value)) {
      copySafeConfigEntries(out, direct.value);
      found = true;
    } else {
      return direct;
    }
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
  const apply = (source) => {
    if (!source || typeof source !== 'object') return;
    for (const [key, value] of Object.entries(source)) {
      if (!prefix) {
        if (!isUnsafeConfigKey(key)) out[key] = value;
        continue;
      }
      if (!key.startsWith(`${prefix}.`)) continue;
      setNestedConfigValue(out, key.slice(prefix.length + 1).split('.'), value);
    }
  };
  apply(typeof bridge.getSettingDefaults === 'function' ? bridge.getSettingDefaults() : {});
  if (languageId) {
    const langDefaults =
      typeof bridge.getLanguageSettingDefaults === 'function'
        ? bridge.getLanguageSettingDefaults(languageId)
        : {};
    if (langDefaults && typeof langDefaults === 'object') {
      for (const [key, value] of Object.entries(langDefaults)) {
        if (typeof bridge.getLanguageSettingDefault === 'function') {
          const allowed = bridge.getLanguageSettingDefault(languageId, key);
          if (!allowed || !allowed.found) continue;
        }
        if (!prefix) {
          if (!isUnsafeConfigKey(key)) out[key] = value;
          continue;
        }
        if (!key.startsWith(`${prefix}.`)) continue;
        setNestedConfigValue(out, key.slice(prefix.length + 1).split('.'), value);
      }
    }
  }
  return out;
}

function resolveConfigurationValue(fullKey, languageId) {
  const settings = (bridge.getSettings ? bridge.getSettings() : {}) || {};
  if (languageId) {
    const languageSettings = languageSettingsFor(settings, languageId);
    if (languageSettings) {
      const override = lookupSetting(languageSettings, fullKey);
      if (override.found) return override;
    }
  }
  const explicit = lookupSetting(settings, fullKey);
  if (explicit.found) return explicit;
  if (languageId) {
    const languageDefault = languageConfigDefaultFor(languageId, fullKey);
    if (languageDefault.found) return languageDefault;
  }
  return configDefaultFor(fullKey);
}

function getConfiguration(section, scope) {
  const prefix = section === undefined || section === null ? '' : String(section);
  const languageId = languageScopeId(scope);
  const fullKey = (key) => (prefix ? `${prefix}.${key}` : String(key));
  const settingsNow = () => (bridge.getSettings ? bridge.getSettings() : {}) || {};
  return {
    get(key, defaultValue) {
      if (key === undefined || key === null || key === '') {
        const settings = settingsNow();
        const explicit = collectConfigSection(settings, prefix);
        const defaults = collectDefaultSection(prefix, languageId);
        if (!prefix) {
          const merged = mergeSafeConfigObjects(defaults, settings);
          return Object.keys(merged).length > 0 || defaultValue === undefined ? merged : defaultValue;
        }
        if (explicit.found && explicit.value !== undefined) {
          if (
            explicit.value &&
            typeof explicit.value === 'object' &&
            !Array.isArray(explicit.value) &&
            Object.keys(defaults).length > 0
          ) {
            return mergeSafeConfigObjects(defaults, explicit.value);
          }
          return explicit.value;
        }
        if (Object.keys(defaults).length > 0) return defaults;
        return defaultValue;
      }
      const result = resolveConfigurationValue(fullKey(key), languageId);
      return result.found ? result.value : defaultValue;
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
        defaultValue: defaultValue.found ? defaultValue.value : undefined,
        defaultLanguageValue: languageDefault.found ? languageDefault.value : undefined,
        globalValue: explicit.found ? explicit.value : undefined,
        workspaceValue: explicit.found ? explicit.value : undefined,
        workspaceFolderValue: undefined,
        globalLanguageValue: languageOverride.found ? languageOverride.value : undefined,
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

function languageIdForPath(path) {
  if (typeof bridge.languageIdForPath === 'function') {
    const contributed = bridge.languageIdForPath(path);
    if (typeof contributed === 'string' && contributed) return contributed;
  }
  const ext = nodePath.extname(String(path || '')).slice(1).toLowerCase();
  return LANGUAGE_BY_EXT[ext] || 'plaintext';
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

function createLanguageStatusItem(id, selector) {
  const bridgeId = `langstatus.${++languageStatusCounter}`;
  let name = id === undefined || id === null ? '' : String(id);
  let severity = 0;
  let text = '';
  let detail;
  let busy = false;
  let command;
  let visible = true;
  let disposed = false;

  const emit = () => {
    if (disposed) return;
    bridge.send({
      type: 'statusBar',
      id: bridgeId,
      text: String(text || name || ''),
      tooltip: tooltipToString(detail || name || ''),
      command: commandToString(command),
      visible,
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
      return undefined;
    },
    set accessibilityInformation(_v) {},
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
    },
  };
  emit();
  return item;
}

// ---------------------------------------------------------------------------
// Language Model API (`vscode.lm`)
// ---------------------------------------------------------------------------

const LanguageModelChatMessageRole = { User: 1, Assistant: 2 };
const LanguageModelChatToolMode = { Auto: 1, Required: 2 };

class LanguageModelTextPart {
  constructor(value) {
    this.value = value === undefined || value === null ? '' : String(value);
  }
}

class LanguageModelToolCallPart {
  constructor(callId, name, input) {
    this.callId = callId === undefined || callId === null ? '' : String(callId);
    this.name = name === undefined || name === null ? '' : String(name);
    this.input = input && typeof input === 'object' ? input : {};
  }
}

class LanguageModelToolResultPart {
  constructor(callId, content) {
    this.callId = callId === undefined || callId === null ? '' : String(callId);
    this.content = Array.isArray(content) ? content.slice() : [];
  }
}

class LanguageModelPromptTsxPart {
  constructor(value) {
    this.value = value;
  }
}

class LanguageModelDataPart {
  constructor(data, mimeType) {
    if (data instanceof Uint8Array) this.data = data;
    else if (data instanceof ArrayBuffer) this.data = new Uint8Array(data);
    else if (ArrayBuffer.isView(data)) {
      this.data = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    } else this.data = new Uint8Array(data || []);
    this.mimeType = mimeType === undefined || mimeType === null ? '' : String(mimeType);
  }
  static image(data, mime) {
    return new LanguageModelDataPart(data, mime || 'image/png');
  }
  static json(value, mime) {
    const json = JSON.stringify(value);
    if (json === undefined) throw new Error('value cannot be JSON-stringified');
    return new LanguageModelDataPart(new TextEncoder().encode(json), mime || 'application/json');
  }
  static text(value, mime) {
    return new LanguageModelDataPart(
      new TextEncoder().encode(value === undefined || value === null ? '' : String(value)),
      mime || 'text/plain'
    );
  }
}

class LanguageModelChatMessage {
  constructor(role, content, name) {
    this.role = role === LanguageModelChatMessageRole.Assistant ? LanguageModelChatMessageRole.Assistant : LanguageModelChatMessageRole.User;
    if (typeof content === 'string') {
      this.content = [new LanguageModelTextPart(content)];
    } else if (Array.isArray(content)) {
      this.content = content.map((part) =>
        typeof part === 'string' ? new LanguageModelTextPart(part) : part
      );
    } else if (content === undefined || content === null) {
      this.content = [];
    } else {
      this.content = [content];
    }
    this.name = name === undefined || name === null ? undefined : String(name);
  }
  static User(content, name) {
    return new LanguageModelChatMessage(LanguageModelChatMessageRole.User, content, name);
  }
  static Assistant(content, name) {
    return new LanguageModelChatMessage(LanguageModelChatMessageRole.Assistant, content, name);
  }
}

class LanguageModelToolResult {
  constructor(content) {
    this.content = Array.isArray(content) ? content.slice() : [];
  }
}

class LanguageModelError extends Error {
  constructor(message, code) {
    super(message === undefined || message === null ? '' : String(message));
    this.name = 'LanguageModelError';
    this.code = code || 'Unknown';
  }
  static NoPermissions(message) {
    return new LanguageModelError(message || 'No permissions to use this language model', 'NoPermissions');
  }
  static Blocked(message) {
    return new LanguageModelError(message || 'Blocked from using this language model', 'Blocked');
  }
  static NotFound(message) {
    return new LanguageModelError(message || 'Language model not found', 'NotFound');
  }
}

class McpStdioServerDefinition {
  constructor(label, command, args, env, version) {
    this.label = label === undefined || label === null ? '' : String(label);
    this.command = command === undefined || command === null ? '' : String(command);
    this.args = Array.isArray(args) ? args.map(String) : [];
    this.env = env && typeof env === 'object' ? { ...env } : {};
    this.version = version === undefined || version === null ? undefined : String(version);
    this.cwd = undefined;
  }
}

class McpHttpServerDefinition {
  constructor(label, uri, headers, version) {
    this.label = label === undefined || label === null ? '' : String(label);
    this.uri = uri instanceof Uri ? uri : Uri.parse(String(uri || ''));
    this.headers = headers && typeof headers === 'object' ? { ...headers } : {};
    this.version = version === undefined || version === null ? undefined : String(version);
  }
}

function lmWrapError(err) {
  if (err instanceof LanguageModelError || err instanceof CancellationError) return err;
  const wrapped = new LanguageModelError(
    err && err.message ? err.message : String(err === undefined ? 'Unknown language model error' : err),
    'Unknown'
  );
  wrapped.cause = err;
  return wrapped;
}

function lmApproxTokens(text) {
  if (text instanceof LanguageModelChatMessage) {
    text = (text.content || [])
      .map((part) => {
        if (typeof part === 'string') return part;
        if (part && typeof part.value === 'string') return part.value;
        if (part && part.content) {
          return part.content
            .map((inner) => (inner && typeof inner.value === 'string' ? inner.value : ''))
            .join(' ');
        }
        return '';
      })
      .join(' ');
  }
  const value = text === undefined || text === null ? '' : String(text);
  if (!value) return 0;
  return Math.max(1, Math.ceil(value.length / 4));
}

function lmSettingsSnapshot() {
  try {
    const settings = bridge.getSettings ? bridge.getSettings() : {};
    return settings && typeof settings === 'object' ? settings : {};
  } catch (_err) {
    return {};
  }
}

function lmEnvValue(name) {
  try {
    return typeof process !== 'undefined' && process.env && process.env[name]
      ? String(process.env[name])
      : '';
  } catch (_err) {
    return '';
  }
}

function localLmConfig() {
  const settings = lmSettingsSnapshot();
  let kind = String(
    settings['bucode.lm.provider'] || lmEnvValue('BUCODE_LM_PROVIDER') || ''
  )
    .trim()
    .toLowerCase();
  let baseUrl = String(
    settings['bucode.lm.baseUrl'] || lmEnvValue('BUCODE_LM_BASE_URL') || ''
  ).trim();
  const model = String(settings['bucode.lm.model'] || lmEnvValue('BUCODE_LM_MODEL') || '').trim();
  if (!kind && !baseUrl) return null;
  if (kind === 'none' || kind === 'disabled' || kind === 'off') return null;
  if (!kind) kind = /11434|\/api\/chat/.test(baseUrl) ? 'ollama' : 'openai';
  if (
    kind === 'openai-compatible' ||
    kind === 'openai_compatible' ||
    kind === 'lmstudio' ||
    kind === 'vllm' ||
    kind === 'localai'
  ) {
    kind = 'openai';
  }
  if (kind !== 'ollama' && kind !== 'openai') kind = 'openai';
  if (!baseUrl) {
    baseUrl = kind === 'ollama' ? 'http://localhost:11434' : 'http://localhost:1234/v1';
  }
  baseUrl = baseUrl.replace(/\/+$/, '');
  const models = [];
  const rawModels = settings['bucode.lm.models'];
  if (Array.isArray(rawModels)) {
    for (const entry of rawModels) {
      if (typeof entry === 'string' && entry.trim()) models.push(entry.trim());
    }
  }
  if (models.length === 0) {
    const fromEnv = lmEnvValue('BUCODE_LM_MODELS');
    if (fromEnv) {
      for (const entry of fromEnv.split(',')) {
        if (entry.trim()) models.push(entry.trim());
      }
    }
  }
  if (model && !models.includes(model)) models.unshift(model);
  const vendorSetting = settings['bucode.lm.vendor'] || lmEnvValue('BUCODE_LM_VENDOR') || '';
  const vendor = String(vendorSetting || 'bucode').trim() || 'bucode';
  const apiKey = String(settings['bucode.lm.apiKey'] || lmEnvValue('BUCODE_LM_API_KEY') || '');
  const headers =
    settings['bucode.lm.headers'] && typeof settings['bucode.lm.headers'] === 'object'
      ? { ...settings['bucode.lm.headers'] }
      : {};
  const maxInputTokens =
    Number(settings['bucode.lm.maxInputTokens']) > 0
      ? Math.trunc(Number(settings['bucode.lm.maxInputTokens']))
      : 16384;
  const maxOutputTokens =
    Number(settings['bucode.lm.maxOutputTokens']) > 0
      ? Math.trunc(Number(settings['bucode.lm.maxOutputTokens']))
      : 4096;
  return {
    kind,
    baseUrl,
    vendor,
    models,
    apiKey,
    headers,
    maxInputTokens,
    maxOutputTokens,
  };
}

function localLmHeaders(cfg, extra) {
  const headers = { ...cfg.headers, ...(extra || {}) };
  if (cfg.apiKey && !headers.Authorization && !headers.authorization) {
    headers.Authorization = `Bearer ${cfg.apiKey}`;
  }
  return headers;
}

async function discoverLocalLmModels(cfg) {
  if (typeof globalThis.fetch !== 'function') return [];
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 2500);
  if (timer && typeof timer.unref === 'function') timer.unref();
  try {
    const path = cfg.kind === 'ollama' ? '/api/tags' : '/models';
    const res = await globalThis.fetch(cfg.baseUrl + path, {
      method: 'GET',
      headers: localLmHeaders(cfg),
      signal: controller.signal,
    });
    if (!res || !res.ok) return [];
    const json = await res.json();
    if (cfg.kind === 'ollama') {
      const list = json && Array.isArray(json.models) ? json.models : [];
      return list
        .map((entry) =>
          entry && typeof entry.name === 'string'
            ? entry.name
            : entry && typeof entry.model === 'string'
              ? entry.model
              : ''
        )
        .filter(Boolean);
    }
    const list =
      json && Array.isArray(json.data)
        ? json.data
        : json && Array.isArray(json.models)
          ? json.models
          : [];
    return list
      .map((entry) =>
        entry && typeof entry.id === 'string'
          ? entry.id
          : entry && typeof entry.name === 'string'
            ? entry.name
            : ''
      )
      .filter(Boolean);
  } catch (_err) {
    return [];
  } finally {
    clearTimeout(timer);
  }
}

async function localLmModelInfos(cfg) {
  let ids = cfg.models.slice();
  if (ids.length === 0) ids = await discoverLocalLmModels(cfg);
  return ids.map((id) => ({
    id,
    name: id,
    family: id,
    version: '1',
    maxInputTokens: cfg.maxInputTokens,
    maxOutputTokens: cfg.maxOutputTokens,
    capabilities: { toolCalling: true, imageInput: cfg.kind === 'openai' },
    detail: cfg.kind === 'ollama' ? 'Ollama' : 'OpenAI-compatible',
    tooltip: `${id} (${cfg.baseUrl})`,
  }));
}

function lmPartToText(part) {
  if (typeof part === 'string') return part;
  if (!part || typeof part !== 'object') return '';
  if (part instanceof LanguageModelTextPart) return part.value;
  if (part instanceof LanguageModelToolCallPart) {
    return `[tool call ${part.name} ${part.callId}: ${JSON.stringify(part.input)}]`;
  }
  if (part instanceof LanguageModelToolResultPart) {
    const body = (part.content || [])
      .map((entry) => (entry && typeof entry.value === 'string' ? entry.value : lmPartToText(entry)))
      .join('');
    return `[tool result ${part.callId}: ${body}]`;
  }
  if (part instanceof LanguageModelDataPart) {
    return `[data ${part.mimeType} ${part.data.length} bytes]`;
  }
  if (typeof part.value === 'string') return part.value;
  if (typeof part.text === 'string') return part.text;
  return '';
}

function localLmDataUrl(part) {
  try {
    if (typeof Buffer !== 'undefined' && Buffer.from) {
      return `data:${part.mimeType || 'application/octet-stream'};base64,${Buffer.from(part.data).toString('base64')}`;
    }
  } catch (_err) {
    // Ignore binary parts that cannot be encoded.
  }
  return '';
}

function localLmMessages(messages, kind) {
  const out = [];
  const callNames = new Map();
  for (const message of Array.isArray(messages) ? messages : []) {
    if (!message || typeof message !== 'object') continue;
    const isAssistant = message.role === LanguageModelChatMessageRole.Assistant;
    const parts = Array.isArray(message.content) ? message.content : [];
    const texts = [];
    const toolCalls = [];
    const toolResults = [];
    const images = [];
    for (const part of parts) {
      if (typeof part === 'string') {
        texts.push(part);
        continue;
      }
      if (!part || typeof part !== 'object') continue;
      if (part instanceof LanguageModelToolCallPart) {
        toolCalls.push(part);
      } else if (part instanceof LanguageModelToolResultPart) {
        toolResults.push(part);
      } else if (part instanceof LanguageModelDataPart) {
        if (typeof part.mimeType === 'string' && part.mimeType.startsWith('image/')) {
          const url = localLmDataUrl(part);
          if (url) images.push({ mimeType: part.mimeType, url, base64: url.slice(url.indexOf(',') + 1) });
        }
      } else if (part instanceof LanguageModelTextPart) {
        texts.push(part.value);
      } else if (typeof part.value === 'string') {
        texts.push(part.value);
      } else if (typeof part.text === 'string') {
        texts.push(part.text);
      }
    }
    const content = texts.join('');
    if (isAssistant) {
      if (toolCalls.length > 0) {
        for (const call of toolCalls) {
          if (call.callId) callNames.set(call.callId, call.name);
        }
        if (kind === 'ollama') {
          out.push({
            role: 'assistant',
            content,
            tool_calls: toolCalls.map((call) => ({
              function: {
                name: call.name,
                arguments: call.input && typeof call.input === 'object' ? call.input : {},
              },
            })),
          });
        } else {
          out.push({
            role: 'assistant',
            content: content || null,
            tool_calls: toolCalls.map((call, index) => ({
              id: call.callId || `call_${out.length}_${index}`,
              type: 'function',
              function: {
                name: call.name,
                arguments: JSON.stringify(
                  call.input && typeof call.input === 'object' ? call.input : {}
                ),
              },
            })),
          });
        }
      } else if (content) {
        out.push({ role: 'assistant', content });
      }
      continue;
    }
    for (const result of toolResults) {
      const body = (result.content || []).map((entry) => lmPartToText(entry)).join('');
      if (kind === 'ollama') {
        const entry = { role: 'tool', content: body };
        const toolName = callNames.get(result.callId);
        if (toolName) entry.tool_name = toolName;
        out.push(entry);
      } else {
        out.push({ role: 'tool', tool_call_id: result.callId, content: body });
      }
    }
    if (kind === 'openai' && images.length > 0) {
      const rich = [];
      if (content) rich.push({ type: 'text', text: content });
      for (const image of images) {
        rich.push({ type: 'image_url', image_url: { url: image.url } });
      }
      out.push({ role: 'user', content: rich });
    } else if (kind === 'ollama' && images.length > 0) {
      const entry = { role: 'user', content };
      entry.images = images.map((image) => image.base64);
      out.push(entry);
    } else if (content) {
      out.push({ role: 'user', content });
    }
  }
  return out;
}

function localLmTools(options) {
  if (!options || !Array.isArray(options.tools) || options.tools.length === 0) return undefined;
  return options.tools.map((tool) => ({
    type: 'function',
    function: {
      name: tool && tool.name ? String(tool.name) : '',
      description: tool && tool.description ? String(tool.description) : '',
      parameters:
        tool && tool.inputSchema && typeof tool.inputSchema === 'object'
          ? tool.inputSchema
          : { type: 'object', properties: {} },
    },
  }));
}

function lmCancellationSubscriber(token, controller) {
  if (!token) return { dispose() {} };
  if (token.isCancellationRequested) {
    controller.abort();
    return { dispose() {} };
  }
  let subscription;
  try {
    subscription = token.onCancellationRequested(() => controller.abort());
  } catch (_err) {
    subscription = undefined;
  }
  return {
    dispose() {
      try {
        if (subscription && typeof subscription.dispose === 'function') subscription.dispose();
      } catch (_err) {
        // ignore
      }
    },
  };
}

function emitLocalToolCalls(toolCalls, progress) {
  const keys = Array.from(toolCalls.keys()).sort((a, b) => Number(a) - Number(b));
  for (const key of keys) {
    const call = toolCalls.get(key);
    let input = {};
    if (typeof call.arguments === 'string' && call.arguments.trim()) {
      try {
        input = JSON.parse(call.arguments);
      } catch (_err) {
        input = { raw: call.arguments };
      }
    } else if (call.arguments && typeof call.arguments === 'object') {
      input = call.arguments;
    }
    progress.report(
      new LanguageModelToolCallPart(call.id || `call_${key}`, call.name || '', input)
    );
  }
}

async function readOpenAiLocalStream(res, progress) {
  const contentType = String((res.headers && res.headers.get('content-type')) || '').toLowerCase();
  if (contentType.includes('application/json')) {
    const json = await res.json();
    const choice = json && json.choices && json.choices[0];
    const message = choice && (choice.message || choice.delta);
    if (message) {
      if (typeof message.content === 'string' && message.content) {
        progress.report(new LanguageModelTextPart(message.content));
      }
      if (Array.isArray(message.tool_calls)) {
        const calls = new Map();
        message.tool_calls.forEach((call, index) => {
          calls.set(index, {
            id: call && call.id ? call.id : '',
            name: call && call.function && call.function.name ? call.function.name : '',
            arguments: call && call.function ? call.function.arguments || '' : '',
          });
        });
        emitLocalToolCalls(calls, progress);
      }
    }
    return;
  }
  if (!res.body) return;
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  const toolCalls = new Map();
  let buffer = '';
  const consumeLine = (rawLine) => {
    const line = rawLine.trim();
    if (!line || line.startsWith(':') || !line.startsWith('data:')) return;
    const data = line.slice(5).trim();
    if (!data || data === '[DONE]') return;
    let json;
    try {
      json = JSON.parse(data);
    } catch (_err) {
      return;
    }
    const choice = json && json.choices && json.choices[0];
    if (!choice) return;
    const delta = choice.delta || choice.message || {};
    if (typeof delta.content === 'string' && delta.content) {
      progress.report(new LanguageModelTextPart(delta.content));
    }
    if (Array.isArray(delta.tool_calls)) {
      for (const call of delta.tool_calls) {
        if (!call) continue;
        const index = call.index !== undefined ? call.index : 0;
        const current = toolCalls.get(index) || { id: '', name: '', arguments: '' };
        if (call.id) current.id = String(call.id);
        if (call.function) {
          if (typeof call.function.name === 'string') current.name += call.function.name;
          if (typeof call.function.arguments === 'string') current.arguments += call.function.arguments;
        }
        toolCalls.set(index, current);
      }
    }
  };
  while (true) {
    const chunk = await reader.read();
    if (chunk.done) break;
    buffer += decoder.decode(chunk.value, { stream: true });
    let newline;
    while ((newline = buffer.indexOf('\n')) >= 0) {
      const line = buffer.slice(0, newline);
      buffer = buffer.slice(newline + 1);
      consumeLine(line);
    }
  }
  buffer += decoder.decode();
  if (buffer.trim()) consumeLine(buffer);
  emitLocalToolCalls(toolCalls, progress);
}

async function readOllamaLocalStream(res, progress) {
  if (!res.body) return;
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  let callCounter = 0;
  const consumeLine = (rawLine) => {
    const line = rawLine.trim();
    if (!line) return false;
    let json;
    try {
      json = JSON.parse(line);
    } catch (_err) {
      return false;
    }
    const message = json && json.message;
    if (message && typeof message.content === 'string' && message.content) {
      progress.report(new LanguageModelTextPart(message.content));
    }
    if (message && Array.isArray(message.tool_calls)) {
      for (const call of message.tool_calls) {
        if (!call) continue;
        const fn = call.function || call;
        let input = {};
        if (typeof fn.arguments === 'string' && fn.arguments.trim()) {
          try {
            input = JSON.parse(fn.arguments);
          } catch (_err) {
            input = { raw: fn.arguments };
          }
        } else if (fn.arguments && typeof fn.arguments === 'object') {
          input = fn.arguments;
        }
        progress.report(
          new LanguageModelToolCallPart(
            call.id || `call_${callCounter++}`,
            fn.name || call.name || '',
            input
          )
        );
      }
    }
    return Boolean(json && json.done);
  };
  let done = false;
  while (!done) {
    const chunk = await reader.read();
    if (chunk.done) break;
    buffer += decoder.decode(chunk.value, { stream: true });
    let newline;
    while (!done && (newline = buffer.indexOf('\n')) >= 0) {
      const line = buffer.slice(0, newline);
      buffer = buffer.slice(newline + 1);
      done = consumeLine(line);
    }
  }
  buffer += decoder.decode();
  if (!done && buffer.trim()) consumeLine(buffer);
}

async function localLmRespond(cfg, model, messages, options, progress, token) {
  if (typeof globalThis.fetch !== 'function') {
    throw new LanguageModelError('fetch is not available in this host', 'Unknown');
  }
  const controller = new AbortController();
  const subscriber = lmCancellationSubscriber(token, controller);
  const signal = controller.signal;
  const chatMessages = localLmMessages(messages, cfg.kind);
  const tools = localLmTools(options);
  try {
    if (cfg.kind === 'ollama') {
      const body = { model: model.id, messages: chatMessages, stream: true };
      if (tools) body.tools = tools;
      const res = await globalThis.fetch(cfg.baseUrl + '/api/chat', {
        method: 'POST',
        headers: localLmHeaders(cfg, { 'Content-Type': 'application/json' }),
        body: JSON.stringify(body),
        signal,
      });
      if (signal.aborted) throw new CancellationError();
      if (!res.ok) {
        const detail = await res.text().catch(() => '');
        throw new LanguageModelError(
          `local language model request failed (${res.status})${detail ? `: ${detail}` : ''}`,
          'Unknown'
        );
      }
      await readOllamaLocalStream(res, progress);
    } else {
      const body = { model: model.id, messages: chatMessages, stream: true };
      if (tools) {
        body.tools = tools;
        if (options && options.toolMode === LanguageModelChatToolMode.Required) {
          body.tool_choice = 'required';
        }
      }
      const res = await globalThis.fetch(cfg.baseUrl + '/chat/completions', {
        method: 'POST',
        headers: localLmHeaders(cfg, { 'Content-Type': 'application/json' }),
        body: JSON.stringify(body),
        signal,
      });
      if (signal.aborted) throw new CancellationError();
      if (!res.ok) {
        const detail = await res.text().catch(() => '');
        throw new LanguageModelError(
          `local language model request failed (${res.status})${detail ? `: ${detail}` : ''}`,
          'Unknown'
        );
      }
      await readOpenAiLocalStream(res, progress);
    }
  } catch (err) {
    if (signal.aborted || (token && token.isCancellationRequested)) {
      throw new CancellationError();
    }
    throw lmWrapError(err);
  } finally {
    subscriber.dispose();
  }
}

function localLmProviderEntry() {
  const cfg = localLmConfig();
  if (!cfg) return null;
  const provider = {
    async provideLanguageModelChatInformation(_options, _token) {
      return localLmModelInfos(cfg);
    },
    provideLanguageModelChatResponse(model, messages, options, progress, token) {
      return localLmRespond(cfg, model, messages, options, progress, token);
    },
    provideTokenCount(_model, text, _token) {
      return Promise.resolve(lmApproxTokens(text));
    },
  };
  return { vendor: cfg.vendor, provider, builtin: true };
}

const lmChatModelProviders = new Map(); // vendor -> { vendor, provider, token, disposeChange }
const lmRegisteredTools = new Map(); // name -> { name, tool, description, inputSchema, tags, token }
const onDidChangeChatModelsEmitter = new EventEmitter();

function lmProviderInfoMethod(provider) {
  if (!provider || typeof provider !== 'object') return undefined;
  return (
    provider.provideLanguageModelChatInformation ||
    provider.provideChatModelInfo ||
    provider.provideLanguageModelChatInfo
  );
}

function lmProviderResponseMethod(provider) {
  if (!provider || typeof provider !== 'object') return undefined;
  return provider.provideLanguageModelChatResponse || provider.provideChatResponse;
}

function lmProviderEntries() {
  const entries = Array.from(lmChatModelProviders.values());
  const local = localLmProviderEntry();
  if (local) entries.unshift(local);
  return entries;
}

function lmSelectorMatches(info, selector) {
  if (!selector || typeof selector !== 'object') return true;
  for (const field of ['vendor', 'family', 'version', 'id']) {
    const wanted = selector[field];
    if (wanted === undefined || wanted === null || wanted === '') continue;
    const expected = String(wanted).toLowerCase();
    const actual = String(info[field] === undefined || info[field] === null ? '' : info[field]).toLowerCase();
    if (actual !== expected) return false;
  }
  return true;
}

function lmSendRequest(entry, modelInfo, messages, options, token) {
  if (!Array.isArray(messages)) {
    return Promise.reject(new TypeError('messages must be an array'));
  }
  if (token && token.isCancellationRequested) {
    return Promise.reject(new CancellationError());
  }
  const provider = entry.provider;
  const responseFn = lmProviderResponseMethod(provider);
  if (typeof responseFn !== 'function') {
    return Promise.reject(
      new LanguageModelError('language model provider does not support chat requests', 'Unknown')
    );
  }
  const requestToken = token || new CancellationTokenSource().token;
  const queue = [];
  let wake = null;
  let ended = false;
  let failure = null;
  const notify = () => {
    if (wake) {
      const fn = wake;
      wake = null;
      fn();
    }
  };
  const progress = {
    report(part) {
      let normalized = part;
      if (typeof part === 'string') {
        normalized = new LanguageModelTextPart(part);
      } else if (
        part &&
        typeof part === 'object' &&
        !(part instanceof LanguageModelTextPart) &&
        !(part instanceof LanguageModelToolCallPart) &&
        !(part instanceof LanguageModelToolResultPart) &&
        !(part instanceof LanguageModelDataPart) &&
        typeof part.value === 'string' &&
        Object.keys(part).length === 1
      ) {
        normalized = new LanguageModelTextPart(part.value);
      }
      queue.push(normalized);
      notify();
    },
  };
  const providerOptions = {
    modelOptions:
      options && typeof options === 'object' && options.modelOptions && typeof options.modelOptions === 'object'
        ? options.modelOptions
        : undefined,
    tools: options && Array.isArray(options.tools) ? options.tools : undefined,
    toolMode:
      options && typeof options.toolMode === 'number'
        ? options.toolMode
        : LanguageModelChatToolMode.Auto,
  };
  try {
    const result = responseFn.call(provider, modelInfo, messages, providerOptions, progress, requestToken);
    Promise.resolve(result).then(
      () => {
        ended = true;
        notify();
      },
      (err) => {
        failure = lmWrapError(err);
        ended = true;
        notify();
      }
    );
  } catch (err) {
    failure = lmWrapError(err);
    ended = true;
  }

  const stream = {
    [Symbol.asyncIterator]() {
      return {
        async next() {
          while (true) {
            if (queue.length > 0) {
              return { value: queue.shift(), done: false };
            }
            if (failure) {
              const err = failure;
              failure = null;
              throw err;
            }
            if (ended) return { value: undefined, done: true };
            await new Promise((resolve) => {
              wake = resolve;
            });
          }
        },
        async return() {
          return { value: undefined, done: true };
        },
      };
    },
  };
  const text = {
    async *[Symbol.asyncIterator]() {
      for await (const part of stream) {
        if (part instanceof LanguageModelTextPart) yield part.value;
        else if (typeof part === 'string') yield part;
      }
    },
  };
  return Promise.resolve({ stream, text });
}

function lmCreateModel(entry, modelInfo) {
  return {
    name: modelInfo.name,
    id: modelInfo.id,
    vendor: entry.vendor,
    family: modelInfo.family,
    version: modelInfo.version,
    maxInputTokens: modelInfo.maxInputTokens,
    maxOutputTokens: modelInfo.maxOutputTokens,
    capabilities: modelInfo.capabilities,
    tooltip: modelInfo.tooltip,
    detail: modelInfo.detail,
    sendRequest(messages, options, token) {
      return lmSendRequest(entry, modelInfo, messages, options, token);
    },
    countTokens(text, token) {
      if (token && token.isCancellationRequested) return Promise.reject(new CancellationError());
      const provider = entry.provider;
      const fn = provider && provider.provideTokenCount;
      if (typeof fn === 'function') {
        const requestToken = token || new CancellationTokenSource().token;
        try {
          return Promise.resolve(fn.call(provider, modelInfo, text, requestToken)).catch((err) => {
            throw lmWrapError(err);
          });
        } catch (err) {
          return Promise.reject(lmWrapError(err));
        }
      }
      return Promise.resolve(lmApproxTokens(text));
    },
  };
}

async function lmActivateProviderExtensions() {
  let extensions = [];
  try {
    extensions = bridge.getExtensions ? bridge.getExtensions() : [];
  } catch (_err) {
    extensions = [];
  }
  for (const ext of Array.isArray(extensions) ? extensions : []) {
    const pkg = ext && ext.packageJSON;
    const contributions =
      pkg && pkg.contributes && Array.isArray(pkg.contributes.languageModelChatProviders)
        ? pkg.contributes.languageModelChatProviders
        : [];
    for (const contribution of contributions) {
      const vendor =
        typeof contribution === 'string'
          ? contribution
          : contribution && typeof contribution === 'object'
            ? contribution.vendor || contribution.id
            : '';
      if (!vendor) continue;
      if (lmChatModelProviders.has(String(vendor))) continue;
      try {
        if (typeof bridge.activateExtension === 'function') {
          await bridge.activateExtension(ext.id);
        }
      } catch (_err) {
        // A failed provider activation simply yields no models for that vendor.
      }
    }
  }
}

async function lmSelectChatModels(selector) {
  const wanted = selector && typeof selector === 'object' ? selector : {};
  const models = [];
  const mayNeedProviders = !wanted.vendor || !lmChatModelProviders.has(String(wanted.vendor));
  if (mayNeedProviders) await lmActivateProviderExtensions();
  for (const entry of lmProviderEntries()) {
    const provider = entry && entry.provider;
    const infoFn = lmProviderInfoMethod(provider);
    if (typeof infoFn !== 'function') continue;
    const source = new CancellationTokenSource();
    let infos;
    try {
      infos = await infoFn.call(provider, { silent: false }, source.token);
    } catch (_err) {
      infos = [];
    } finally {
      try {
        source.dispose();
      } catch (_err) {
        // ignore
      }
    }
    for (const info of Array.isArray(infos) ? infos : []) {
      if (!info || typeof info !== 'object') continue;
      const id = String(
        info.id !== undefined && info.id !== null
          ? info.id
          : info.model !== undefined && info.model !== null
            ? info.model
            : ''
      );
      if (!id) continue;
      const modelInfo = {
        ...info,
        id,
        name: typeof info.name === 'string' && info.name ? info.name : id,
        family: typeof info.family === 'string' && info.family ? info.family : id,
        version: typeof info.version === 'string' && info.version ? info.version : '1',
        maxInputTokens: Number(info.maxInputTokens) || 0,
        maxOutputTokens: Number(info.maxOutputTokens) || 0,
        capabilities:
          info.capabilities && typeof info.capabilities === 'object' ? info.capabilities : {},
        vendor: entry.vendor,
      };
      if (!lmSelectorMatches(modelInfo, wanted)) continue;
      models.push(lmCreateModel(entry, modelInfo));
    }
  }
  return models;
}

function lmToolMetadata(name) {
  const metadata = { description: '', inputSchema: undefined, tags: [] };
  let extensions = [];
  try {
    extensions = bridge.getExtensions ? bridge.getExtensions() : [];
  } catch (_err) {
    extensions = [];
  }
  for (const ext of Array.isArray(extensions) ? extensions : []) {
    const pkg = ext && ext.packageJSON;
    if (!pkg || typeof pkg !== 'object') continue;
    const contributions =
      (pkg.contributes && pkg.contributes.languageModelTools) || pkg.languageModelTools;
    const list = Array.isArray(contributions) ? contributions : [];
    for (const entry of list) {
      if (!entry || typeof entry !== 'object') continue;
      const entryName =
        typeof entry.name === 'string'
          ? entry.name
          : typeof entry.toolName === 'string'
            ? entry.toolName
            : '';
      if (entryName !== name) continue;
      if (typeof entry.modelDescription === 'string' && entry.modelDescription) {
        metadata.description = entry.modelDescription;
      } else if (typeof entry.description === 'string' && entry.description) {
        metadata.description = entry.description;
      } else if (typeof entry.userDescription === 'string' && !metadata.description) {
        metadata.description = entry.userDescription;
      } else if (typeof entry.displayName === 'string' && !metadata.description) {
        metadata.description = entry.displayName;
      }
      if (entry.inputSchema && typeof entry.inputSchema === 'object') {
        metadata.inputSchema = entry.inputSchema;
      }
      if (Array.isArray(entry.tags)) {
        metadata.tags = entry.tags.filter((tag) => typeof tag === 'string');
      }
    }
  }
  return metadata;
}

const ChatLocation = {
  Panel: 1,
  Terminal: 2,
  Notebook: 3,
  Editor: 4,
  Unknown: 5,
};

const ChatResultFeedbackKind = { Unhelpful: 0, Helpful: 1 };

function wrapChatMarkdown(value) {
  if (value instanceof MarkdownString) return value;
  return new MarkdownString(value === undefined || value === null ? '' : String(value));
}

class ChatResponseMarkdownPart {
  constructor(value) {
    this.value = wrapChatMarkdown(value);
  }
}

class ChatResponseFileTreePart {
  constructor(value, baseUri) {
    this.value = Array.isArray(value) ? value : [];
    this.baseUri = baseUri;
  }
}

class ChatResponseAnchorPart {
  constructor(value, title) {
    this.value = value;
    this.title = title;
  }
}

class ChatResponseProgressPart {
  constructor(value) {
    this.value = value === undefined || value === null ? '' : String(value);
  }
}

class ChatResponseReferencePart {
  constructor(value, iconPath) {
    this.value = value;
    this.iconPath = iconPath;
  }
}

class ChatResponseCommandButtonPart {
  constructor(value) {
    this.value = value;
  }
}

class ChatRequestTurn {
  constructor(prompt, command, references, participant, toolReferences) {
    this.prompt = String(prompt === undefined || prompt === null ? '' : prompt);
    this.command = command === null ? undefined : command;
    this.references = Array.isArray(references) ? references : [];
    this.participant = String(participant === undefined || participant === null ? '' : participant);
    this.toolReferences = Array.isArray(toolReferences) ? toolReferences : [];
  }
}

class ChatResponseTurn {
  constructor(response, result, participant, command) {
    this.response = Array.isArray(response) ? response : [];
    this.result = result && typeof result === 'object' ? result : {};
    this.participant = String(participant === undefined || participant === null ? '' : participant);
    if (command !== undefined && command !== null) this.command = command;
  }
}

function createChatParticipant(id, handler) {
  const participantId = String(id === undefined || id === null ? '' : id).trim();
  if (!participantId) throw new Error('chat participant id must be a non-empty string');
  if (typeof handler !== 'function') {
    throw new Error('createChatParticipant requires a request handler function');
  }
  const feedbackEmitter = new EventEmitter();
  const token = {};
  let disposed = false;
  const participant = {
    id: participantId,
    requestHandler: handler,
    followupProvider: undefined,
    onDidReceiveFeedback: feedbackEmitter.event,
    dispose() {
      if (disposed) return;
      disposed = true;
      try {
        if (typeof bridge.unregisterChatParticipant === 'function') {
          bridge.unregisterChatParticipant(participantId, token);
        }
      } catch (_err) {
        // ignore
      }
      try {
        feedbackEmitter.dispose();
      } catch (_err) {
        // ignore
      }
    },
  };
  if (typeof bridge.registerChatParticipant === 'function') {
    bridge.registerChatParticipant(participantId, participant, token);
  }
  return participant;
}

const chat = {
  createChatParticipant,
};

const lmMcpProviders = new Map();

const lm = {
  onDidChangeChatModels: onDidChangeChatModelsEmitter.event,
  selectChatModels(selector) {
    return lmSelectChatModels(selector);
  },
  registerLanguageModelChatProvider(vendor, provider) {
    const id = String(vendor === undefined || vendor === null ? '' : vendor).trim();
    if (!id) throw new Error('language model chat provider vendor must be a non-empty string');
    if (!provider || typeof provider !== 'object') {
      throw new Error('language model chat provider must be an object');
    }
    const token = {};
    const previous = lmChatModelProviders.get(id);
    if (previous) {
      try {
        if (previous.disposeChange) previous.disposeChange.dispose();
      } catch (_err) {
        // ignore
      }
    }
    const entry = { vendor: id, provider, token, disposeChange: null };
    if (typeof provider.onDidChangeLanguageModelChatInformation === 'function') {
      try {
        const disposable = provider.onDidChangeLanguageModelChatInformation(() => {
          onDidChangeChatModelsEmitter.fire();
        });
        entry.disposeChange = disposable;
      } catch (_err) {
        // A provider without working change events still serves models.
      }
    }
    lmChatModelProviders.set(id, entry);
    onDidChangeChatModelsEmitter.fire();
    return new Disposable(() => {
      const current = lmChatModelProviders.get(id);
      if (!current || current.token !== token) return;
      try {
        if (current.disposeChange) current.disposeChange.dispose();
      } catch (_err) {
        // ignore
      }
      lmChatModelProviders.delete(id);
      onDidChangeChatModelsEmitter.fire();
    });
  },
  registerChatModelProvider(vendor, provider) {
    return lm.registerLanguageModelChatProvider(vendor, provider);
  },
  registerTool(name, tool) {
    const id = String(name === undefined || name === null ? '' : name).trim();
    if (!id) throw new Error('language model tool name must be a non-empty string');
    if (!tool || typeof tool !== 'object' || typeof tool.invoke !== 'function') {
      throw new Error('language model tool must implement invoke()');
    }
    const metadata = lmToolMetadata(id);
    const token = {};
    lmRegisteredTools.set(id, {
      name: id,
      tool,
      description: metadata.description,
      inputSchema: metadata.inputSchema,
      tags: metadata.tags,
      token,
    });
    return new Disposable(() => {
      const current = lmRegisteredTools.get(id);
      if (current && current.token === token) lmRegisteredTools.delete(id);
    });
  },
  get tools() {
    return Array.from(lmRegisteredTools.values()).map((entry) => ({
      name: entry.name,
      description: entry.description,
      inputSchema: entry.inputSchema,
      tags: entry.tags.slice(),
    }));
  },
  async invokeTool(name, options, token) {
    const id = String(name === undefined || name === null ? '' : name).trim();
    if (token && token.isCancellationRequested) throw new CancellationError();
    let entry = lmRegisteredTools.get(id);
    if (!entry) {
      let extensions = [];
      try {
        extensions = bridge.getExtensions ? bridge.getExtensions() : [];
      } catch (_err) {
        extensions = [];
      }
      for (const ext of Array.isArray(extensions) ? extensions : []) {
        const pkg = ext && ext.packageJSON;
        const contributions =
          pkg && pkg.contributes && Array.isArray(pkg.contributes.languageModelTools)
            ? pkg.contributes.languageModelTools
            : [];
        const contributes = contributions.some(
          (tool) =>
            tool &&
            typeof tool === 'object' &&
            (tool.name === id || tool.toolName === id)
        );
        if (!contributes) continue;
        try {
          if (typeof bridge.activateExtension === 'function') {
            await bridge.activateExtension(ext.id);
          }
        } catch (_err) {
          // Activation failure surfaces as a missing tool below.
        }
        entry = lmRegisteredTools.get(id);
        if (entry) break;
      }
    }
    if (!entry) throw new Error(`Language model tool '${id}' is not registered`);
    const requestToken = token || new CancellationTokenSource().token;
    const opts =
      options && typeof options === 'object' ? options : { input: undefined, toolInvocationToken: undefined };
    const result = await entry.tool.invoke(opts, requestToken);
    if (result === undefined) return new LanguageModelToolResult([]);
    if (Array.isArray(result)) return new LanguageModelToolResult(result);
    return result;
  },
  registerMcpServerDefinitionProvider(id, provider) {
    const key = String(id === undefined || id === null ? '' : id);
    if (!key) throw new Error('MCP server definition provider id must be a non-empty string');
    const token = {};
    lmMcpProviders.set(key, { provider, token });
    return new Disposable(() => {
      const current = lmMcpProviders.get(key);
      if (current && current.token === token) lmMcpProviders.delete(key);
    });
  },
};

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
      const options =
        id === 'vscode.openWith'
          ? args[2] && typeof args[2] === 'object'
            ? args[2]
            : {}
          : args[1] && typeof args[1] === 'object'
            ? args[1]
            : {};
      if (target && bridge.showDocument) {
        return Promise.resolve(bridge.showDocument(target, options)).then(() => undefined);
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
    reveal(_element, _options) {
      return Promise.resolve();
    },
    dispose() {
      selectionEmitter.dispose();
      expandEmitter.dispose();
      collapseEmitter.dispose();
      visibilityEmitter.dispose();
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

function customEditorTextDocument(path) {
  const snapshot = typeof bridge.getDocument === 'function' ? bridge.getDocument(path) : undefined;
  if (snapshot) {
    const doc = documentFromSnapshot(snapshot);
    if (doc) return doc;
  }
  let text = '';
  try {
    text = nodeFs.readFileSync(path, 'utf8');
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
      const document = customEditorTextDocument(path);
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
  bridge.send({ type: 'message', level, text: String(message) });
  const items = rawItems.filter(
    (item) =>
      typeof item === 'string' ||
      (item && typeof item === 'object' && typeof item.title === 'string')
  );
  if (items.length === 0) return Promise.resolve(undefined);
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
    const cwd = options.cwd ? pathOfUriOrPath(options.cwd) || String(options.cwd) : undefined;
    return {
      name,
      source,
      kind: 'shell',
      commandLine:
        execution.commandLine !== undefined && execution.commandLine !== null
          ? String(execution.commandLine)
          : undefined,
      command:
        execution.command !== undefined && execution.command !== null
          ? String(execution.command)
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
  get terminals() {
    return terminals.slice();
  },
  get activeTerminal() {
    return activeTerminal;
  },
  get state() {
    return { ...currentWindowState };
  },
  get activeColorTheme() {
    return { kind: activeColorThemeKind };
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
  onDidChangeVisibleTextEditors: onDidChangeVisibleTextEditorsEmitter.event,
  onDidChangeActiveColorTheme: onDidChangeActiveColorThemeEmitter.event,
  onDidChangeWindowState: onDidChangeWindowStateEmitter.event,
  onDidOpenTerminal: onDidOpenTerminalEmitter.event,
  onDidCloseTerminal: onDidCloseTerminalEmitter.event,
  onDidChangeActiveTerminal: onDidChangeActiveTerminalEmitter.event,
  onDidChangeTerminalState: onDidChangeTerminalStateEmitter.event,
};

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
      try {
        entry.changeSub.dispose();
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

function taskShellQuote(value, shellQuoting) {
  const text =
    value && typeof value === 'object' && typeof value.value === 'string'
      ? value.value
      : String(value === undefined || value === null ? '' : value);
  const mode =
    value && typeof value === 'object' && typeof value.quoting === 'number'
      ? value.quoting
      : undefined;
  const opts = shellQuoting && typeof shellQuoting === 'object' ? shellQuoting : {};
  if (mode === ShellQuoting.Strong) {
    const q = typeof opts.strong === 'string' && opts.strong ? opts.strong : "'";
    return `${q}${text.split(q).join('\\' + q)}${q}`;
  }
  if (mode === ShellQuoting.Weak) {
    const q = typeof opts.weak === 'string' && opts.weak ? opts.weak : '"';
    return `${q}${text.split(q).join('\\' + q)}${q}`;
  }
  if (mode === ShellQuoting.Escape) {
    if (typeof opts.escape === 'string') {
      return Array.from(text)
        .map((ch) => (/\s/.test(ch) ? opts.escape + ch : ch))
        .join('');
    }
    if (opts.escape && typeof opts.escape === 'object') {
      const chars = String(opts.escape.charsToEscape || '');
      const esc = String(opts.escape.escapeChar || '');
      return Array.from(text)
        .map((ch) => (chars.includes(ch) ? esc + ch : ch))
        .join('');
    }
    return text.replace(/ /g, '\\ ');
  }
  if (/\s/.test(text)) {
    const q = typeof opts.strong === 'string' && opts.strong ? opts.strong : "'";
    return `${q}${text.split(q).join('\\' + q)}${q}`;
  }
  return text;
}

function shellExecutionCommandLine(execution) {
  if (typeof execution.commandLine === 'string') return execution.commandLine;
  if (execution.command === undefined || execution.command === null) return '';
  const opts = execution.options && typeof execution.options === 'object' ? execution.options : {};
  const command = taskShellQuote(execution.command, opts.shellQuoting);
  const args = Array.isArray(execution.args)
    ? execution.args.map((arg) => taskShellQuote(arg, opts.shellQuoting))
    : [];
  return [command, ...args].filter((part) => part.length > 0).join(' ');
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
  saveAll(includeUntitled) {
    const docs = this.textDocuments || [];
    const paths = docs
      .filter((doc) => includeUntitled || (!doc.isUntitled && doc.uri && doc.uri.scheme !== 'untitled'))
      .map((doc) => doc.fileName)
      .filter((p) => typeof p === 'string' && p);
    if (paths.length === 0) return Promise.resolve(true);
    if (typeof bridge.saveAll === 'function') {
      return Promise.resolve(bridge.saveAll(paths)).then((ok) => ok === true);
    }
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
  fs: {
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
  },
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
  try {
    onDidChangeDiagnosticsEmitter.fire({ uris: [asUriOrParse(path)] });
  } catch (_err) {
    // Listener failures must not break diagnostic publishing.
  }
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
  createLanguageStatusItem(id, selector) {
    return createLanguageStatusItem(id, selector);
  },
  createDiagnosticCollection: diagnosticCollection,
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

const env = {
  appName: 'bucode',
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

const EndOfLine = { LF: 2, CRLF: 1 };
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
const ColorThemeKind = { Light: 1, Dark: 2, HighContrast: 3 };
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
  tasks,
  env,
  debug,
  DebugSession,
  DebugConsole,
  DebugConfigurationProviderTriggerKind,
  DebugAdapterExecutable,
  DebugAdapterServer,
  Breakpoint,
  SourceBreakpoint,
  FunctionBreakpoint,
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
  SemanticTokensBuilder,
  LinkedEditingRanges,
  CallHierarchyIncomingCall,
  CallHierarchyOutgoingCall,
  SignatureHelpTriggerKind,
  ParameterInformation,
  SignatureInformation,
  SignatureHelp,
  CallHierarchyItem,
  DocumentDropEdit,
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
  Diagnostic,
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
  QuickPickItemKind,
  LanguageStatusSeverity,
  InputBoxValidationSeverity,
  QuickInputButtons,
  l10n,
  lm,
  chat,
  ChatLocation,
  ChatResultFeedbackKind,
  ChatRequestTurn,
  ChatResponseTurn,
  ChatResponseMarkdownPart,
  ChatResponseFileTreePart,
  ChatResponseAnchorPart,
  ChatResponseProgressPart,
  ChatResponseReferencePart,
  ChatResponseCommandButtonPart,
  LanguageModelChatMessage,
  LanguageModelChatMessageRole,
  LanguageModelChatToolMode,
  LanguageModelError,
  LanguageModelTextPart,
  LanguageModelToolCallPart,
  LanguageModelToolResultPart,
  LanguageModelPromptTsxPart,
  LanguageModelToolResult,
  LanguageModelDataPart,
  McpStdioServerDefinition,
  McpHttpServerDefinition,
};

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

module.exports = api;
