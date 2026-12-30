// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
// Lazy-loaded language model / chat API implementation for the extension host
// shim. Kept out of the eager vscode-shim.js bundle so extensions that never
// touch `vscode.lm` or `vscode.chat` don't pay its parse/compile cost at host
// startup.

'use strict';

module.exports = function createLmShim(core) {
  const {
    bridge,
    CancellationError,
    CancellationTokenSource,
    Disposable,
    EventEmitter,
    MarkdownString,
    Uri,
  } = core;

// ---------------------------------------------------------------------------
// Language Model API (`vscode.lm`)
// ---------------------------------------------------------------------------

const LanguageModelChatMessageRole = { User: 1, Assistant: 2, System: 3 };
const LanguageModelChatToolMode = { Auto: 1, Required: 2 };
const LanguageModelPartAudience = { Assistant: 0, User: 1, Extension: 2 };

class LanguageModelTextPart {
  constructor(value, audience) {
    this.value = value === undefined || value === null ? '' : String(value);
    this.audience = audience;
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
  constructor(callId, content, isError) {
    this.callId = callId === undefined || callId === null ? '' : String(callId);
    this.content = Array.isArray(content) ? content.slice() : [];
    this.isError = Boolean(isError);
  }
}

class LanguageModelPromptTsxPart {
  constructor(value) {
    this.value = value;
  }
}

class LanguageModelDataPart {
  constructor(data, mimeType, audience) {
    if (data instanceof Uint8Array) this.data = data;
    else if (data instanceof ArrayBuffer) this.data = new Uint8Array(data);
    else if (ArrayBuffer.isView(data)) {
      this.data = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    } else this.data = new Uint8Array(data || []);
    this.mimeType = mimeType === undefined || mimeType === null ? '' : String(mimeType);
    this.audience = audience;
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

class LanguageModelThinkingPart {
  constructor(value, id, metadata) {
    this.value = value;
    this.id = id;
    this.metadata = metadata;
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

class LanguageModelToolResult2 extends LanguageModelToolResult {
  constructor(content) {
    super(content);
  }
}

class ExtendedLanguageModelToolResult extends LanguageModelToolResult {
  constructor(content) {
    super(content);
    this.toolResultMessage = undefined;
    this.toolResultDetails = undefined;
    this.toolMetadata = undefined;
    this.hasError = undefined;
  }
}

class LanguageModelToolExtensionSource {
  constructor(id, label) {
    this.id = id === undefined || id === null ? '' : String(id);
    this.label = label === undefined || label === null ? '' : String(label);
  }
}

class LanguageModelToolMCPSource {
  constructor(label, name, instructions) {
    this.label = label === undefined || label === null ? '' : String(label);
    this.name = name === undefined || name === null ? '' : String(name);
    this.instructions = instructions;
  }
}

class McpToolInvocationContentData {
  constructor(data, mimeType) {
    if (data instanceof Uint8Array) this.data = data;
    else if (data instanceof ArrayBuffer) this.data = new Uint8Array(data);
    else if (ArrayBuffer.isView(data)) {
      this.data = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    } else this.data = new Uint8Array(data || []);
    this.mimeType = mimeType === undefined || mimeType === null ? '' : String(mimeType);
  }
}

const NewSymbolNameTag = { AIGenerated: 1 };
const NewSymbolNameTriggerKind = { Invoke: 0, Automatic: 1 };

class NewSymbolName {
  constructor(newSymbolName, tags) {
    this.newSymbolName = newSymbolName === undefined || newSymbolName === null ? '' : String(newSymbolName);
    this.tags = tags;
  }
}

const McpToolAvailability = { Initial: 0, Dynamic: 1 };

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
  const internalSource = new CancellationTokenSource();
  const requestToken = internalSource.token;
  let cancelledSub;
  if (token) {
    if (token.isCancellationRequested) {
      internalSource.cancel();
    } else if (typeof token.onCancellationRequested === 'function') {
      try {
        cancelledSub = token.onCancellationRequested(() => internalSource.cancel());
      } catch (_err) {
        cancelledSub = undefined;
      }
    }
  }
  const MAX_QUEUED_PARTS = 4096;
  const queue = [];
  let wake = null;
  let ended = false;
  let failure = null;
  let stopped = false;
  let cleanedUp = false;
  const cleanup = () => {
    if (cleanedUp) return;
    cleanedUp = true;
    try {
      if (cancelledSub && typeof cancelledSub.dispose === 'function') cancelledSub.dispose();
    } catch (_err) {
      // ignore
    }
    try {
      internalSource.dispose();
    } catch (_err) {
      // ignore
    }
  };
  const notify = () => {
    if (wake) {
      const fn = wake;
      wake = null;
      fn();
    }
  };
  const progress = {
    report(part) {
      if (stopped || ended || requestToken.isCancellationRequested) return;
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
      if (queue.length >= MAX_QUEUED_PARTS) {
        failure = new LanguageModelError(
          'language model response exceeded the buffered part limit',
          'Unknown'
        );
        ended = true;
        try {
          internalSource.cancel();
        } catch (_err) {
          // ignore
        }
        cleanup();
        notify();
        return;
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
        if (!stopped) {
          ended = true;
          notify();
        }
        cleanup();
      },
      (err) => {
        if (!stopped) {
          failure = lmWrapError(err);
          ended = true;
          notify();
        }
        cleanup();
      }
    );
  } catch (err) {
    if (!stopped) {
      failure = lmWrapError(err);
      ended = true;
    }
    cleanup();
  }

  const stream = {
    [Symbol.asyncIterator]() {
      return {
        async next() {
          while (true) {
            if (stopped) return { value: undefined, done: true };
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
          if (!stopped) {
            stopped = true;
            queue.length = 0;
            try {
              internalSource.cancel();
            } catch (_err) {
              // ignore
            }
            cleanup();
            notify();
          }
          return { value: undefined, done: true };
        },
        async throw(err) {
          if (!stopped) {
            stopped = true;
            queue.length = 0;
            try {
              internalSource.cancel();
            } catch (_err) {
              // ignore
            }
            cleanup();
            notify();
          }
          throw err;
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
  const wantedVendor =
    wanted.vendor === undefined || wanted.vendor === null || wanted.vendor === ''
      ? undefined
      : String(wanted.vendor);
  const mayNeedProviders = !wantedVendor || !lmChatModelProviders.has(wantedVendor);
  if (mayNeedProviders) await lmActivateProviderExtensions();
  for (const entry of lmProviderEntries()) {
    if (wantedVendor && entry.vendor !== wantedVendor) continue;
    const provider = entry && entry.provider;
    const infoFn = lmProviderInfoMethod(provider);
    if (typeof infoFn !== 'function') continue;
    const source = new CancellationTokenSource();
    let infos;
    try {
      // Model selection is automatic discovery, matching VS Code's silent
      // query so providers with unconfigured credentials skip network I/O.
      infos = await infoFn.call(provider, { silent: true }, source.token);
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

const ChatResultFeedbackKind = { Unhelpful: 0, Helpful: 1, Undone: 2, Accepted: 3, Bug: 4 };
const ChatErrorLevel = { Info: 0, Warning: 1, Error: 2 };
const ChatQuestionType = { Text: 1, SingleSelect: 2, MultiSelect: 3 };
const ChatRequestEditedFileEventKind = { Keep: 1, Undo: 2, UserModification: 3 };
const ChatResponseClearToPreviousToolInvocationReason = {
  NoReason: 0,
  FilteredContentRetry: 1,
  CopyrightContentRetry: 2,
};
const ChatResponseReferencePartStatusKind = { Complete: 1, Partial: 2, Omitted: 3 };

function wrapChatMarkdown(value) {
  if (value instanceof MarkdownString) return value;
  return new MarkdownString(value === undefined || value === null ? '' : String(value));
}

class ChatResponseMarkdownPart {
  constructor(value) {
    this.value = wrapChatMarkdown(value);
  }
}

class ChatResponseMarkdownWithVulnerabilitiesPart {
  constructor(value, vulnerabilities) {
    this.value = wrapChatMarkdown(value);
    this.vulnerabilities = Array.isArray(vulnerabilities) ? vulnerabilities : [];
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
    this.value2 = value;
    this.title = title;
  }
}

class ChatResponseProgressPart {
  constructor(value) {
    this.value = value === undefined || value === null ? '' : String(value);
  }
}

class ChatResponseProgressPart2 extends ChatResponseProgressPart {
  constructor(value, task) {
    super(value);
    this.task = task;
  }
}

class ChatResponseThinkingProgressPart {
  constructor(value, id, metadata, task) {
    this.value = value;
    this.id = id;
    this.metadata = metadata;
    this.task = task;
  }
}

class ChatResponseReferencePart {
  constructor(value, iconPath, options) {
    this.value = value;
    this.iconPath = iconPath;
    this.options = options;
  }
}

class ChatResponseCodeCitationPart {
  constructor(value, license, snippet) {
    this.value = value;
    this.license = license;
    this.snippet = snippet;
  }
}

class ChatResponseCodeblockUriPart {
  constructor(value, isEdit, undoStopId) {
    this.value = value;
    this.isEdit = isEdit;
    this.undoStopId = undoStopId;
  }
}

class ChatResponseWarningPart {
  constructor(value) {
    this.value = wrapChatMarkdown(value);
  }
}

class ChatResponseInfoPart {
  constructor(value) {
    this.value = wrapChatMarkdown(value);
  }
}

function isWorkspaceEditLike(value) {
  return Boolean(
    value &&
      typeof value === 'object' &&
      !Array.isArray(value) &&
      typeof value.entries === 'function'
  );
}

function chatUriPathText(value) {
  if (value === undefined || value === null) return '';
  if (typeof value === 'string') return value;
  if (typeof value.fsPath === 'string') return value.fsPath;
  if (typeof value.path === 'string') return value.path;
  try {
    return String(value);
  } catch (_err) {
    return '';
  }
}

function workspaceEditTextEditsForUri(edit, uri) {
  if (!isWorkspaceEditLike(edit)) return [];
  if (typeof edit.get === 'function') {
    try {
      const list = edit.get(uri);
      if (Array.isArray(list)) return list.slice();
    } catch (_err) {
      // Fall through to the entries() view below.
    }
  }
  const target = chatUriPathText(uri);
  let entries = [];
  try {
    entries = edit.entries() || [];
  } catch (_err) {
    entries = [];
  }
  const result = [];
  for (const entry of Array.isArray(entries) ? entries : []) {
    if (!entry || typeof entry !== 'object') continue;
    if (target && chatUriPathText(entry.uri) !== target) continue;
    result.push({
      range: { start: entry.start, end: entry.end },
      newText: entry.text === undefined || entry.text === null ? '' : String(entry.text),
    });
  }
  return result;
}

class ChatResponseTextEditPart {
  constructor(uri, edits) {
    this.uri = uri;
    if (edits === true) {
      this.isDone = true;
      this.edits = [];
    } else if (isWorkspaceEditLike(edits)) {
      this.isDone = false;
      this.edits = workspaceEditTextEditsForUri(edits, uri);
      // Keep the original WorkspaceEdit (including file operations) without
      // changing the enumerable API shape extensions expect.
      Object.defineProperty(this, '_workspaceEdit', {
        value: edits,
        enumerable: false,
        configurable: false,
        writable: false,
      });
    } else {
      this.isDone = false;
      this.edits = Array.isArray(edits) ? edits.slice() : edits === undefined || edits === null ? [] : [edits];
    }
  }
}

class ChatResponseNotebookEditPart {
  constructor(uri, edits) {
    this.uri = uri;
    if (edits === true) {
      this.isDone = true;
      this.edits = [];
    } else {
      this.edits = Array.isArray(edits) ? edits.slice() : edits === undefined || edits === null ? [] : [edits];
    }
  }
}

class ChatResponseWorkspaceEditPart {
  constructor(edits) {
    if (isWorkspaceEditLike(edits)) {
      this.edit = edits;
      let entries = [];
      try {
        entries = edits.entries() || [];
      } catch (_err) {
        entries = [];
      }
      this.edits = Array.isArray(entries) ? entries.slice() : [];
    } else if (Array.isArray(edits)) {
      // Legacy array input: keep both the historical `.edits` field and the
      // modern `.edit` name pointing at the retained data.
      this.edit = edits;
      this.edits = edits;
    } else {
      this.edit = edits;
      this.edits = [];
    }
  }
}

class ChatResponseConfirmationPart {
  constructor(title, message, data, buttons) {
    this.title = title;
    this.message = message;
    this.data = data;
    this.buttons = buttons;
  }
}

class ChatQuestion {
  constructor(id, type, title, options) {
    this.id = id;
    this.type = type;
    this.title = title;
    this.message = options && options.message;
    this.options = options && options.options;
    this.defaultValue = options && options.defaultValue;
    this.allowFreeformInput = options && options.allowFreeformInput;
  }
}

class ChatResponseQuestionCarouselPart {
  constructor(questions, allowSkip) {
    this.questions = Array.isArray(questions) ? questions : [];
    this.allowSkip = allowSkip === undefined ? true : Boolean(allowSkip);
  }
}

class ChatResponseMovePart {
  constructor(uri, range) {
    this.uri = uri;
    this.range = range;
  }
}

class ChatResponseExtensionsPart {
  constructor(extensions) {
    this.extensions = Array.isArray(extensions) ? extensions.slice() : [];
  }
}

class ChatResponseExternalEditPart {
  constructor(uris, callback) {
    this.uris = Array.isArray(uris) ? uris.slice() : [];
    this.callback = callback;
    this.applied = new Promise((resolve) => {
      this.didGetApplied = resolve;
    });
  }
}

class ChatResponsePullRequestPart {
  constructor(uriOrCommand, title, description, author, linkTag) {
    this.title = title;
    this.description = description;
    this.author = author;
    this.linkTag = linkTag;
    if (uriOrCommand instanceof Uri) {
      this.uri = uriOrCommand;
      this.command = { title: 'Open Pull Request', command: 'vscode.open', arguments: [uriOrCommand] };
    } else {
      this.command = uriOrCommand;
    }
  }
}

class ChatResponseMultiDiffPart {
  constructor(value, title, readOnly) {
    this.value = Array.isArray(value) ? value : [];
    this.title = title;
    this.readOnly = readOnly;
  }
}

class ChatResponseAutoModeResolutionPart {
  constructor(resolvedModel) {
    this.resolvedModel = resolvedModel;
  }
}

class ChatResponseVoiceProgressPart {
  constructor(id, value) {
    this.id = id;
    this.value = value;
  }
}

class ChatResponseCommandButtonPart {
  constructor(value) {
    this.value = value;
  }
}

class ChatReferenceBinaryData {
  constructor(mimeType, data, reference) {
    this.mimeType = mimeType;
    this.data = typeof data === 'function' ? data : () => Promise.resolve(data);
    this.reference = reference;
  }
}

class ChatReferenceDiagnostic {
  constructor(diagnostics) {
    this.diagnostics = Array.isArray(diagnostics) ? diagnostics : [];
  }
}

class ChatRequestEditorData {
  constructor(editor, document, selection, wholeRange) {
    if (arguments.length <= 3) {
      this.document = editor;
      this.selection = document;
      this.wholeRange = selection;
    } else {
      this.editor = editor;
      this.document = document;
      this.selection = selection;
      this.wholeRange = wholeRange;
    }
  }
}

class ChatRequestNotebookData {
  constructor(cell) {
    this.cell = cell;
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

class ChatRequestTurn2 extends ChatRequestTurn {
  constructor(prompt, command, references, participant, toolReferences, editedFileEvents) {
    super(prompt, command, references, participant, toolReferences);
    if (Array.isArray(editedFileEvents)) this.editedFileEvents = editedFileEvents;
  }
}

class ChatResponseTurn2 extends ChatResponseTurn {
  constructor(response, result, participant, command) {
    super(response, result, participant, command);
  }
}

class ChatToolInvocationPart {
  constructor(toolName, toolCallId, isError) {
    this.toolName = String(toolName === undefined || toolName === null ? '' : toolName);
    this.toolCallId = String(toolCallId === undefined || toolCallId === null ? '' : toolCallId);
    this.isError = Boolean(isError);
    this.isComplete = false;
    this.isConfirmed = false;
    this.invocationMessage = undefined;
    this.originMessage = undefined;
    this.toolSpecificData = undefined;
  }
}

function createChatParticipant(id, handler) {
  const participantId = String(id === undefined || id === null ? '' : id).trim();
  if (!participantId) throw new Error('chat participant id must be a non-empty string');
  if (typeof handler !== 'function') {
    throw new Error('createChatParticipant requires a request handler function');
  }
  const feedbackEmitter = new EventEmitter();
  const actionEmitter = new EventEmitter();
  const token = {};
  let disposed = false;
  const participant = {
    id: participantId,
    iconPath: undefined,
    requestHandler: handler,
    followupProvider: undefined,
    helpTextPrefix: undefined,
    helpTextPostfix: undefined,
    additionalWelcomeMessage: undefined,
    titleProvider: undefined,
    summarizer: undefined,
    supportIssueReporting: false,
    onDidReceiveFeedback: feedbackEmitter.event,
    onDidPerformAction: actionEmitter.event,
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
        actionEmitter.dispose();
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

const onDidDisposeChatSessionEmitter = new EventEmitter();

const chat = {
  createChatParticipant,
  onDidDisposeChatSession: onDidDisposeChatSessionEmitter.event,
  registerChatSessionItemProvider(chatSessionType, provider) {
    const id = String(
      chatSessionType === undefined || chatSessionType === null ? '' : chatSessionType
    ).trim();
    if (!id) throw new Error('chat session item provider type must be a non-empty string');
    if (!provider || typeof provider !== 'object') {
      throw new Error('chat session item provider must be an object');
    }
    return new Disposable(() => {});
  },
  registerChatAttachContextProvider(id, provider) {
    const key = String(id === undefined || id === null ? '' : id).trim();
    if (!key) throw new Error('chat attach context provider id must be a non-empty string');
    if (!provider || typeof provider !== 'object') {
      throw new Error('chat attach context provider must be an object');
    }
    return new Disposable(() => {});
  },
  registerChatTabContextProvider(selector, id, provider) {
    const key = String(id === undefined || id === null ? '' : id).trim();
    if (!selector || typeof selector !== 'object') {
      throw new Error('chat tab context provider selector must be an object');
    }
    if (!key) throw new Error('chat tab context provider id must be a non-empty string');
    if (!provider || typeof provider !== 'object') {
      throw new Error('chat tab context provider must be an object');
    }
    return new Disposable(() => {});
  },
  registerChatSessionContentProvider(chatSessionType, provider, participant, options) {
    const id = String(
      chatSessionType === undefined || chatSessionType === null ? '' : chatSessionType
    ).trim();
    if (!id) throw new Error('chat session content provider type must be a non-empty string');
    if (!provider || typeof provider !== 'object') {
      throw new Error('chat session content provider must be an object');
    }
    const token = {};
    chatSessionContentProviders.set(id, { provider, participant, options, token });
    return new Disposable(() => {
      const current = chatSessionContentProviders.get(id);
      if (current && current.token === token) chatSessionContentProviders.delete(id);
    });
  },
  registerChatParticipantDetectionProvider(provider) {
    if (!provider || typeof provider !== 'object') {
      throw new Error('chat participant detection provider must be an object');
    }
    const token = {};
    chatParticipantDetectionProviders.push({ provider, token });
    return new Disposable(() => {
      const index = chatParticipantDetectionProviders.findIndex((entry) => entry.token === token);
      if (index >= 0) chatParticipantDetectionProviders.splice(index, 1);
    });
  },
  registerMappedEditsProvider2(provider) {
    if (!provider || typeof provider !== 'object') {
      throw new Error('mapped edits provider must be an object');
    }
    return new Disposable(() => {});
  },
};

const chatSessionContentProviders = new Map();
const chatParticipantDetectionProviders = [];

const lmMcpProviders = new Map();
const lmEmbeddingProviders = new Map();
const lmIgnoredFileProviders = [];
const onDidChangeEmbeddingModelsEmitter = new EventEmitter();

const lm = {
  onDidChangeChatModels: onDidChangeChatModelsEmitter.event,
  onDidChangeEmbeddingModels: onDidChangeEmbeddingModelsEmitter.event,
  get embeddingModels() {
    return Array.from(lmEmbeddingProviders.keys()).map((id) => ({
      id,
      name: id,
      vendor: id.split('.')[0] || 'unknown',
      family: id.split('.')[1] || id,
      version: '1',
      maxInputTokens: 8192,
    }));
  },
  registerEmbeddingsProvider(modelId, provider) {
    const id = String(modelId === undefined || modelId === null ? '' : modelId).trim();
    if (!id) throw new Error('embeddings provider model id must be a non-empty string');
    if (!provider || typeof provider !== 'object') {
      throw new Error('embeddings provider must be an object');
    }
    const token = {};
    lmEmbeddingProviders.set(id, { provider, token });
    onDidChangeEmbeddingModelsEmitter.fire();
    return new Disposable(() => {
      const current = lmEmbeddingProviders.get(id);
      if (current && current.token === token) {
        lmEmbeddingProviders.delete(id);
        onDidChangeEmbeddingModelsEmitter.fire();
      }
    });
  },
  selectChatModels(selector) {
    return lmSelectChatModels(selector);
  },
  async fileIsIgnored(uri, token) {
    for (const entry of lmIgnoredFileProviders.slice()) {
      if (entry.provider && typeof entry.provider.provideFileIgnored === 'function') {
        if (await entry.provider.provideFileIgnored(uri, token)) return true;
      }
    }
    return false;
  },
  registerIgnoredFileProvider(provider) {
    if (!provider || typeof provider !== 'object') {
      throw new Error('ignored file provider must be an object');
    }
    const token = {};
    lmIgnoredFileProviders.push({ provider, token });
    return new Disposable(() => {
      const index = lmIgnoredFileProviders.findIndex((entry) => entry.token === token);
      if (index >= 0) lmIgnoredFileProviders.splice(index, 1);
    });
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

  return {
    lm,
    chat,
    ChatLocation,
    ChatResultFeedbackKind,
    ChatErrorLevel,
    ChatQuestion,
    ChatQuestionType,
    ChatReferenceBinaryData,
    ChatReferenceDiagnostic,
    ChatRequestEditedFileEventKind,
    ChatRequestEditorData,
    ChatRequestNotebookData,
    ChatRequestTurn,
    ChatRequestTurn2,
    ChatResponseTurn,
    ChatResponseTurn2,
    ChatToolInvocationPart,
    ChatResponseClearToPreviousToolInvocationReason,
    ChatResponseReferencePartStatusKind,
    ChatResponseMarkdownPart,
    ChatResponseMarkdownWithVulnerabilitiesPart,
    ChatResponseFileTreePart,
    ChatResponseAnchorPart,
    ChatResponseProgressPart,
    ChatResponseProgressPart2,
    ChatResponseThinkingProgressPart,
    ChatResponseReferencePart,
    ChatResponseReferencePart2: ChatResponseReferencePart,
    ChatResponseCodeCitationPart,
    ChatResponseCodeblockUriPart,
    ChatResponseWarningPart,
    ChatResponseInfoPart,
    ChatResponseTextEditPart,
    ChatResponseNotebookEditPart,
    ChatResponseWorkspaceEditPart,
    ChatResponseConfirmationPart,
    ChatResponseQuestionCarouselPart,
    ChatResponseMovePart,
    ChatResponseExtensionsPart,
    ChatResponseExternalEditPart,
    ChatResponsePullRequestPart,
    ChatResponseMultiDiffPart,
    ChatResponseAutoModeResolutionPart,
    ChatResponseVoiceProgressPart,
    ChatResponseCommandButtonPart,
    LanguageModelChatMessage,
    LanguageModelChatMessageRole,
    LanguageModelChatToolMode,
    LanguageModelError,
    LanguageModelTextPart,
    LanguageModelTextPart2: LanguageModelTextPart,
    LanguageModelToolCallPart,
    LanguageModelToolResultPart,
    LanguageModelToolResultPart2: LanguageModelToolResultPart,
    LanguageModelPromptTsxPart,
    LanguageModelToolResult,
    LanguageModelToolResult2,
    ExtendedLanguageModelToolResult,
    LanguageModelDataPart,
    LanguageModelDataPart2: LanguageModelDataPart,
    LanguageModelPartAudience,
    LanguageModelThinkingPart,
    LanguageModelToolExtensionSource,
    LanguageModelToolMCPSource,
    McpToolInvocationContentData,
    McpToolAvailability,
    NewSymbolName,
    NewSymbolNameTag,
    NewSymbolNameTriggerKind,
    McpStdioServerDefinition,
    McpHttpServerDefinition,
  };
};
