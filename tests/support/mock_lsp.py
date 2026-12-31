#!/usr/bin/env python3
"""Deterministic mock language server for bucode tests.

Speaks LSP over stdin/stdout (Content-Length framing) and implements:
- initialize/initialized/shutdown/exit
- incremental textDocument/didOpen, didChange, didSave, didClose
- textDocument/publishDiagnostics (every "ERROR" token is an error, "warnme" a warning)
- textDocument/completion (static items plus the current word prefix)
- textDocument/hover (returns the current line in a markdown code block)
- textDocument/definition (returns line 0, column 0 of the document)
- textDocument/formatting (replaces "fmt_me" with "FORMATTED" across the doc)
- textDocument/rename (WorkspaceEdit documentChanges replacing all "fmt_me"
  occurrences with the requested newName; if an unopened sibling file
  "rename_other.py" exists next to the document, it is included too so
  unopened-file edit application can be tested)
- textDocument/references (current doc line 0 col 0 plus the next line col 0)
- textDocument/documentHighlight (all "highlight_me" occurrences)
- textDocument/documentLink (LINK -> sibling linked.py file target)
- textDocument/linkedEditingRange (all identifier occurrences matching the word
  under the cursor, with an identifier wordPattern)
- textDocument/selectionRange (word -> line -> document chain)
- textDocument/codeAction (edit-based "Replace with FORMATTED" quickfix, a
  command-only "Run Mock Command" action with command "mock.run", and an
  unresolved "Resolve Replacement" action carrying data for codeAction/resolve)
- codeAction/resolve (returns an edit replacing "resolve_me" with "RESOLVED")
- textDocument/inlayHint (inferred types for "let" lines plus textEdits and
  resolve data for "hint_fix"/"hint_resolve" markers)
- inlayHint/resolve (returns an edit replacing "hint_resolve" with "HINT_RESOLVED")
- textDocument/codeLens (resolved "mock.run" lenses for "fn" lines plus an
  unresolved "fn resolve_me" lens carrying data for codeLens/resolve)
- codeLens/resolve (fills in the command for unresolved lenses)
- workspace/executeCommand (logs "command:<command>:<arguments-json>" and succeeds)
- workspace/configuration server->client request right after initialized
"""
import json
import os
import re
import sys
from urllib.parse import quote, unquote, urlparse


def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.decode("utf-8")
        if line in ("\r\n", "\n"):
            break
        key, _, value = line.partition(":")
        headers[key.strip().lower()] = value.strip()
    length = int(headers.get("content-length", "0"))
    data = sys.stdin.buffer.read(length)
    if not data:
        return None
    return json.loads(data.decode("utf-8"))


def send(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii"))
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()


def log(msg):
    send({"jsonrpc": "2.0", "method": "window/logMessage", "params": {"type": 3, "message": msg}})


def uri_to_path(uri):
    return unquote(urlparse(uri).path)


def path_to_uri(path):
    return "file://" + quote(path)


class ProtocolError(Exception):
    pass


PROTOCOL_ERRORS = []


def protocol_error(message):
    PROTOCOL_ERRORS.append(message)
    log("protocol-error: " + message)


def line_spans(text):
    """Return ``(start, content_end)`` for each line.

    ``\\r\\n``, bare ``\\n`` and bare ``\\r`` are all line terminators (LSP
    positions exclude the terminator), matching the protocol's definition of
    line endings rather than Python's newline-only ``str.split``.
    """
    spans = []
    start = 0
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == "\r":
            spans.append((start, i))
            i += 2 if i + 1 < n and text[i + 1] == "\n" else 1
            start = i
        elif ch == "\n":
            spans.append((start, i))
            i += 1
            start = i
        else:
            i += 1
    spans.append((start, n))
    return spans


def split_lines(text):
    return [text[start:end] for start, end in line_spans(text)]


def occurrences(text, needle):
    out = []
    for li, line in enumerate(split_lines(text)):
        start = 0
        while True:
            idx = line.find(needle, start)
            if idx < 0:
                break
            end = idx + len(needle)
            out.append(
                {
                    "range": {
                        "start": {"line": li, "character": col_utf16(line, idx)},
                        "end": {"line": li, "character": col_utf16(line, end)},
                    },
                    "newText": "",
                }
            )
            start = end
    return out


def replace_edits(text, needle, replacement):
    edits = occurrences(text, needle)
    for e in edits:
        e["newText"] = replacement
    return edits


DOCS = {}
SEMANTIC_RESULTS = {}


def semantic_token_data(text):
    keywords = {
        "def", "return", "class", "if", "else", "for", "in",
        "import", "from", "as", "True", "False", "None",
    }
    pattern = re.compile(r'"[^"]*"|[A-Za-z_][A-Za-z0-9_]*|\d+')
    encoded = []
    prev_line = 0
    prev_start = 0
    for li, line in enumerate(split_lines(text)):
        for match in pattern.finditer(line):
            word = match.group(0)
            modifier_mask = 0
            if word.startswith('"'):
                token_type = 3
            elif word.isdigit():
                token_type = 5
            elif word in keywords:
                token_type = 0
            elif word == "alpha":
                token_type = 2
                modifier_mask = 1  # declaration
            elif word == "value":
                token_type = 1
                modifier_mask = 2  # readonly
            else:
                token_type = 1
            start = col_utf16(line, match.start())
            length = col_utf16(line, match.end()) - start
            if length <= 0:
                continue
            if li != prev_line:
                delta_line = li - prev_line
                delta_start = start
            else:
                delta_line = 0
                delta_start = start - prev_start
            prev_line = li
            prev_start = start
            encoded.extend([delta_line, delta_start, length, token_type, modifier_mask])
    return encoded


def semantic_delta_edits(old, new):
    if old == new:
        return []
    prefix = 0
    limit = min(len(old), len(new))
    while prefix < limit and old[prefix] == new[prefix]:
        prefix += 1
    suffix = 0
    while (
        suffix < len(old) - prefix
        and suffix < len(new) - prefix
        and old[len(old) - 1 - suffix] == new[len(new) - 1 - suffix]
    ):
        suffix += 1
    return [
        {
            "start": prefix,
            "deleteCount": len(old) - prefix - suffix,
            "data": new[prefix : len(new) - suffix],
        }
    ]


def identifier_at(text, line_no, character):
    lines = split_lines(text)
    if not (0 <= line_no < len(lines)):
        return None
    line = lines[line_no]
    idx = utf16_to_index(line, character)
    if idx is None:
        idx = 0
    if not line:
        return None
    if idx >= len(line):
        idx = len(line) - 1
    if not (line[idx].isalnum() or line[idx] == "_"):
        return None
    start = idx
    while start > 0 and (line[start - 1].isalnum() or line[start - 1] == "_"):
        start -= 1
    end = idx
    while end < len(line) and (line[end].isalnum() or line[end] == "_"):
        end += 1
    return line[start:end], start, end


def call_item_for_name(uri, text, name):
    lines = split_lines(text)
    for li, line in enumerate(lines):
        if not line.startswith("def "):
            continue
        if line[4:].split("(")[0].strip() != name:
            continue
        start = line.find(name)
        return {
            "name": name,
            "kind": 12,
            "detail": "def " + name + "()",
            "uri": uri,
            "range": {
                "start": {"line": li, "character": 0},
                "end": {"line": li, "character": col_utf16(line, len(line))},
            },
            "selectionRange": {
                "start": {"line": li, "character": col_utf16(line, start)},
                "end": {"line": li, "character": col_utf16(line, start + len(name))},
            },
            "data": {"kind": "call", "name": name},
        }
    return None


def class_item_for_name(uri, text, name):
    lines = split_lines(text)
    for li, line in enumerate(lines):
        stripped = line.strip()
        if not stripped.startswith("class "):
            continue
        match = re.match(r"class\s+([A-Za-z_][A-Za-z0-9_]*)", stripped)
        if not match or match.group(1) != name:
            continue
        start = line.find(name)
        return {
            "name": name,
            "kind": 5,
            "detail": "class " + name,
            "uri": uri,
            "range": {
                "start": {"line": li, "character": 0},
                "end": {"line": li, "character": col_utf16(line, len(line))},
            },
            "selectionRange": {
                "start": {"line": li, "character": col_utf16(line, start)},
                "end": {"line": li, "character": col_utf16(line, start + len(name))},
            },
            "data": {"kind": "type", "name": name},
        }
    return None


def class_bases(text, name):
    lines = split_lines(text)
    for line in lines:
        stripped = line.strip()
        if not stripped.startswith("class "):
            continue
        match = re.match(
            r"class\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?:\(([^)]*)\))?\s*:", stripped
        )
        if not match or match.group(1) != name:
            continue
        raw_bases = match.group(2) or ""
        return [base.strip() for base in raw_bases.split(",") if base.strip()]
    return None


def call_incoming(uri, text, name):
    lines = split_lines(text)
    current_def = None
    callers = {}
    for li, line in enumerate(lines):
        if line.startswith("def "):
            current_def = line[4:].split("(")[0].strip()
            continue
        if line.startswith("class "):
            current_def = None
            continue
        if current_def is None or current_def == name:
            continue
        for match in re.finditer(r"\b" + re.escape(name) + r"\s*\(", line):
            start = match.start()
            callers.setdefault(current_def, []).append(
                {
                    "start": {"line": li, "character": col_utf16(line, start)},
                    "end": {"line": li, "character": col_utf16(line, start + len(name))},
                }
            )
    out = []
    for caller, ranges in callers.items():
        item = call_item_for_name(uri, text, caller)
        if item is not None:
            out.append({"from": item, "fromRanges": ranges})
    return out


def call_outgoing(uri, text, name):
    lines = split_lines(text)
    start_line = None
    for li, line in enumerate(lines):
        if line.startswith("def ") and line[4:].split("(")[0].strip() == name:
            start_line = li
            break
    if start_line is None:
        return []
    end_line = len(lines)
    for li in range(start_line + 1, len(lines)):
        if lines[li].startswith("def ") or lines[li].startswith("class "):
            end_line = li
            break
    calls = {}
    for li in range(start_line + 1, end_line):
        line = lines[li]
        for match in re.finditer(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*\(", line):
            callee = match.group(1)
            if callee == name or call_item_for_name(uri, text, callee) is None:
                continue
            start = match.start()
            calls.setdefault(callee, []).append(
                {
                    "start": {"line": li, "character": col_utf16(line, start)},
                    "end": {"line": li, "character": col_utf16(line, start + len(callee))},
                }
            )
    out = []
    for callee, ranges in calls.items():
        item = call_item_for_name(uri, text, callee)
        if item is not None:
            out.append({"to": item, "fromRanges": ranges})
    return out


def utf16_col(line, ch):
    units = 0
    for i, c in enumerate(line):
        if units >= ch:
            return i
        units += 2 if ord(c) > 0xFFFF else 1
    return len(line)


def col_utf16(line, idx):
    return sum(2 if ord(c) > 0xFFFF else 1 for c in line[:idx])


def utf16_to_index(line, character):
    """Convert a UTF-16 code-unit offset to a Python string index.

    Returns ``None`` for negative/out-of-range offsets or an offset that lands
    inside a surrogate pair.
    """
    if not isinstance(character, int) or isinstance(character, bool) or character < 0:
        return None
    units = 0
    for i, ch in enumerate(line):
        if units == character:
            return i
        units += 2 if ord(ch) > 0xFFFF else 1
        if units > character:
            return None
    return len(line) if units == character else None


def position_offset(text, spans, position, label):
    if not isinstance(position, dict):
        raise ProtocolError(f"{label}: missing position")
    line_no = position.get("line")
    character = position.get("character")
    if not isinstance(line_no, int) or isinstance(line_no, bool) or line_no < 0:
        raise ProtocolError(f"{label}: invalid line {line_no!r}")
    if line_no >= len(spans):
        raise ProtocolError(
            f"{label}: line {line_no} out of range (document has {len(spans)} lines)"
        )
    start, end = spans[line_no]
    line = text[start:end]
    index = utf16_to_index(line, character)
    if index is None:
        raise ProtocolError(
            f"{label}: invalid UTF-16 character {character!r} on line {line_no} "
            f"(line length {col_utf16(line, len(line))})"
        )
    return start + index


def apply_change(text, change):
    if not isinstance(change, dict):
        raise ProtocolError("content change is not an object")
    replacement = change.get("text")
    if not isinstance(replacement, str):
        raise ProtocolError("content change missing string text")
    if "range" not in change or change["range"] is None:
        return replacement
    r = change["range"]
    if not isinstance(r, dict):
        raise ProtocolError("change range is not an object")
    spans = line_spans(text)
    start_off = position_offset(text, spans, r.get("start"), "range.start")
    end_off = position_offset(text, spans, r.get("end"), "range.end")
    if start_off > end_off:
        raise ProtocolError(
            f"range start {r.get('start')} is after end {r.get('end')}"
        )
    return text[:start_off] + replacement + text[end_off:]


def publish(uri):
    doc = DOCS.get(uri)
    if not doc:
        return
    diags = []
    for li, line in enumerate(split_lines(doc["text"])):
        col = line.find("ERROR")
        if col >= 0:
            diags.append(
                {
                    "range": {
                        "start": {"line": li, "character": col_utf16(line, col)},
                        "end": {"line": li, "character": col_utf16(line, col + 5)},
                    },
                    "severity": 1,
                    "source": "mock-lsp",
                    "code": "E001",
                    "message": "mock error token",
                }
            )
        col = line.find("warnme")
        if col >= 0:
            diags.append(
                {
                    "range": {
                        "start": {"line": li, "character": col_utf16(line, col)},
                        "end": {"line": li, "character": col_utf16(line, col + 6)},
                    },
                    "severity": 2,
                    "source": "mock-lsp",
                    "message": "mock warning token",
                }
            )
    send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "diagnostics": diags}})


def handle(msg):
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}

    if method is None:
        # Response to our workspace/configuration request.
        if mid == 900:
            log("config-reply:" + json.dumps(msg.get("result")))
        if mid in (910, 911, 912, 913):
            log("refresh-reply:" + str(mid) + ":" + json.dumps(msg.get("result")))
        if mid == 920:
            log("apply-edit-reply:" + json.dumps(msg.get("result"), sort_keys=True))
        if mid == 921:
            log("apply-edit-stale-reply:" + json.dumps(msg.get("result"), sort_keys=True))
        return

    if method == "initialize":
        ws_caps = (params.get("capabilities") or {}).get("workspace") or {}
        log("workspace-caps:" + json.dumps(ws_caps, sort_keys=True))
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "capabilities": {
                        "textDocumentSync": {"openClose": True, "change": 2, "save": {"includeText": False}},
                        "completionProvider": {
                            "triggerCharacters": ["."],
                            "allCommitCharacters": [".", ";"],
                            "resolveProvider": True,
                        },
                        "hoverProvider": True,
                        "definitionProvider": True,
                        "documentFormattingProvider": True,
                        "renameProvider": True,
                        "referencesProvider": True,
                        "documentHighlightProvider": True,
                        "documentLinkProvider": True,
                        "linkedEditingRangeProvider": True,
                        "selectionRangeProvider": True,
                        "callHierarchyProvider": True,
                        "typeHierarchyProvider": True,
                        "codeActionProvider": {"resolveProvider": True},
                        "foldingRangeProvider": True,
                        "inlayHintProvider": {"resolveProvider": True},
                        "codeLensProvider": {"resolveProvider": True},
                        "semanticTokensProvider": {
                            "legend": {
                                "tokenTypes": ["keyword", "variable", "function", "string", "comment", "number"],
                                "tokenModifiers": ["declaration", "readonly", "deprecated"],
                            },
                            "full": {"delta": True},
                        },
                        "executeCommandProvider": {"commands": ["mock.run"]},
                        "workspace": {
                            "fileOperations": {
                                "didCreate": {"filters": [{"scheme": "file"}]},
                                "didRename": {"filters": [{"scheme": "file"}]},
                                "didDelete": {"filters": [{"scheme": "file"}]},
                            }
                        },
                    },
                    "serverInfo": {"name": "mock-lsp", "version": "1.0"},
                },
            }
        )
        return

    if method == "initialized":
        log("initialized")
        # Exercise the server->client request path.
        send({"jsonrpc": "2.0", "id": 900, "method": "workspace/configuration", "params": {"items": [{"section": "mock"}]}})
        return

    if method == "textDocument/didOpen":
        td = params["textDocument"]
        text = td.get("text", "")
        uri = td["uri"]
        DOCS[uri] = {"text": text, "version": td.get("version", 0)}
        publish(uri)
        if "SERVER_APPLY_EDIT_STALE" in text:
            edits = replace_edits(text, "SERVER_APPLY_EDIT_STALE", "STALE")
            send(
                {
                    "jsonrpc": "2.0",
                    "id": 921,
                    "method": "workspace/applyEdit",
                    "params": {
                        "label": "stale mock edit",
                        "edit": {
                            "documentChanges": [
                                {
                                    "textDocument": {"uri": uri, "version": 999999},
                                    "edits": edits,
                                }
                            ]
                        },
                    },
                }
            )
            log("apply-edit-stale-sent")
        elif "SERVER_APPLY_EDIT" in text:
            edits = replace_edits(text, "SERVER_APPLY_EDIT", "APPLIED")
            send(
                {
                    "jsonrpc": "2.0",
                    "id": 920,
                    "method": "workspace/applyEdit",
                    "params": {
                        "label": "mock edit",
                        "edit": {"changes": {uri: edits}},
                    },
                }
            )
            log("apply-edit-sent")
        return

    if method in (
        "workspace/didCreateFiles",
        "workspace/didRenameFiles",
        "workspace/didDeleteFiles",
    ):
        log("file-op:" + method + ":" + json.dumps(params.get("files", []), sort_keys=True))
        return

    if method == "textDocument/didChange":
        td = params.get("textDocument") or {}
        uri = td.get("uri", "")
        doc = DOCS.get(uri)
        if doc is None:
            protocol_error(f"didChange for unopened document {uri!r}")
            return
        version = td.get("version")
        if not isinstance(version, int) or isinstance(version, bool):
            protocol_error(f"didChange for {uri!r}: invalid version {version!r}")
            return
        if version <= doc.get("version", 0):
            protocol_error(
                f"stale didChange for {uri!r}: version {version} <= {doc.get('version', 0)}"
            )
            return
        text = doc["text"]
        changes = params.get("contentChanges")
        if not isinstance(changes, list):
            protocol_error(f"didChange for {uri!r}: contentChanges is not a list")
            return
        try:
            for change in changes:
                text = apply_change(text, change)
        except ProtocolError as error:
            protocol_error(f"invalid didChange for {uri!r}: {error}")
            return
        doc["text"] = text
        doc["version"] = version
        publish(uri)
        return

    if method == "textDocument/didSave":
        return

    if method == "textDocument/didClose":
        uri = params["textDocument"]["uri"]
        DOCS.pop(uri, None)
        SEMANTIC_RESULTS.pop(uri, None)
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "diagnostics": []}})
        return

    if method == "textDocument/completion":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        pos = params["position"]
        line_no = pos["line"]
        character = pos["character"]
        context = params.get("context") or {}
        log(
            "completion-ctx:"
            + str(context.get("triggerKind"))
            + ":"
            + str(context.get("triggerCharacter"))
            + ":"
            + str(line_no)
            + ":"
            + str(character)
        )
        lines = split_lines(doc["text"])
        line = lines[line_no] if line_no < len(lines) else ""
        items = [
            {"label": "alpha_fn", "kind": 3, "detail": "fn() -> i32", "insertText": "alpha_fn()", "documentation": "Alpha function"},
            {"label": "alpha_var", "kind": 6, "detail": "i32", "insertText": "alpha_var"},
            {"label": "beta", "kind": 3, "insertText": "beta"},
        ]
        if "FMT" in line:
            items.insert(
                0,
                {
                    "label": "FMT_DONE",
                    "insertText": "FMT_DONE",
                    "textEdit": {
                        "range": {
                            "start": {"line": line_no, "character": 0},
                            "end": {"line": line_no, "character": col_utf16(line, len(line))},
                        },
                        "newText": "FMT_DONE",
                    },
                },
            )
        if "RESOLVE" in line:
            items = [
                {
                    "label": "resolve_me",
                    "kind": 3,
                    "insertText": "resolve_me",
                    "labelDetails": {"detail": "()", "description": "fn"},
                    "data": {"token": 42},
                }
            ]
        if "DEFAULTS" in line:
            start = {
                "start": {"line": line_no, "character": 0},
                "end": {"line": line_no, "character": character},
            }
            replace = {
                "start": {"line": line_no, "character": 0},
                "end": {"line": line_no, "character": col_utf16(line, len(line))},
            }
            send(
                {
                    "jsonrpc": "2.0",
                    "id": mid,
                    "result": {
                        "isIncomplete": False,
                        "itemDefaults": {
                            "commitCharacters": [";"],
                            "insertTextFormat": 2,
                            "data": {"default": True},
                            "editRange": {"insert": start, "replace": replace},
                        },
                        "items": [
                            {
                                "label": "default_snip",
                                "kind": 3,
                                "labelDetails": {"detail": "(${1:x})", "description": "snippet"},
                                "textEditText": "default_snip(${1:x})$0",
                            },
                            {
                                "label": "plain_override",
                                "kind": 3,
                                "insertTextFormat": 1,
                                "textEditText": "plain_override",
                                "deprecated": True,
                            },
                        ],
                    },
                }
            )
            return
        if "COMMIT" in line:
            items = [
                {
                    "label": "commit_me",
                    "kind": 3,
                    "insertText": "commit_me",
                    "commitCharacters": [";"],
                    "data": {"commit": True},
                }
            ]
        if "ADDEDIT" in line:
            items = [
                {
                    "label": "add_edit",
                    "kind": 3,
                    "textEdit": {
                        "range": {
                            "start": {"line": line_no, "character": 0},
                            "end": {"line": line_no, "character": character},
                        },
                        "newText": "add_edit",
                    },
                    "additionalTextEdits": [
                        {
                            "range": {
                                "start": {"line": 1, "character": 0},
                                "end": {"line": 1, "character": 1},
                            },
                            "newText": "X",
                        }
                    ],
                }
            ]
        send({"jsonrpc": "2.0", "id": mid, "result": {"isIncomplete": False, "items": items}})
        return

    if method == "completionItem/resolve":
        item = params
        log("resolve:" + str(item.get("label")) + ":" + json.dumps(item.get("data")))
        resolved = dict(item)
        resolved["detail"] = "resolved detail"
        resolved["documentation"] = {"kind": "markdown", "value": "Resolved docs"}
        resolved["additionalTextEdits"] = [
            {
                "range": {
                    "start": {"line": 1, "character": 0},
                    "end": {"line": 1, "character": 1},
                },
                "newText": "R",
            }
        ]
        resolved["command"] = {
            "title": "Resolved Command",
            "command": "mock.run",
            "arguments": ["resolved"],
        }
        send({"jsonrpc": "2.0", "id": mid, "result": resolved})
        return

    if method == "textDocument/hover":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        line_no = params["position"]["line"]
        lines = split_lines(doc["text"])
        line = lines[line_no] if line_no < len(lines) else ""
        value = f"```\n{line}\n```\n\nline {line_no + 1} of `{uri.rsplit('/', 1)[-1]}`"
        send({"jsonrpc": "2.0", "id": mid, "result": {"contents": {"kind": "markdown", "value": value}}})
        return

    if method == "textDocument/documentSymbol":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        lines = split_lines(doc["text"])
        symbols = []
        for li, line in enumerate(lines):
            stripped = line.lstrip()
            if stripped.startswith("def ") or stripped.startswith("fn "):
                name = stripped.split()[1].split("(")[0].rstrip(":") if len(stripped.split()) > 1 else "symbol"
                col = col_utf16(line, line.find(name))
                symbols.append({
                    "name": name,
                    "kind": 12,
                    "range": {"start": {"line": li, "character": 0}, "end": {"line": li, "character": col_utf16(line, len(line))}},
                    "selectionRange": {"start": {"line": li, "character": col}, "end": {"line": li, "character": col_utf16(line, line.find(name) + len(name))}},
                    "children": [],
                })
        if not symbols:
            symbols.append({
                "name": "x",
                "kind": 13,
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
            })
        send({"jsonrpc": "2.0", "id": mid, "result": symbols})
        return

    if method == "textDocument/definition":
        uri = params["textDocument"]["uri"]
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "uri": uri,
                    "range": {
                        "start": {"line": 0, "character": 0},
                        "end": {"line": 0, "character": 3},
                    },
                },
            }
        )
        return

    if method == "textDocument/formatting":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        lines = split_lines(doc["text"])
        new_text = doc["text"].replace("fmt_me", "FORMATTED")
        last_line = len(lines) - 1
        end_char = col_utf16(lines[-1], len(lines[-1]))
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": [
                    {
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": last_line, "character": end_char},
                        },
                        "newText": new_text,
                    }
                ],
            }
        )
        return

    if method == "textDocument/rename":
        uri = params["textDocument"]["uri"]
        new_name = params.get("newName", "renamed")
        doc = DOCS.get(uri, {"text": ""})
        changes = [
            {
                "textDocument": {"uri": uri, "version": doc.get("version", 0)},
                "edits": replace_edits(doc["text"], "fmt_me", new_name),
            }
        ]
        # Unopened-file coverage: only included when the test creates it.
        other = os.path.join(os.path.dirname(uri_to_path(uri)), "rename_other.py")
        if os.path.isfile(other):
            try:
                with open(other, "r", encoding="utf-8") as fh:
                    other_text = fh.read()
            except OSError:
                other_text = ""
            other_edits = replace_edits(other_text, "fmt_me", new_name)
            if other_edits:
                changes.append(
                    {
                        "textDocument": {"uri": path_to_uri(other)},
                        "edits": other_edits,
                    }
                )
        send({"jsonrpc": "2.0", "id": mid, "result": {"documentChanges": changes}})
        return

    if method == "textDocument/references":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        lines = split_lines(doc["text"])
        second_line = 1 if len(lines) > 1 else 0
        second_end = col_utf16(lines[second_line], min(3, len(lines[second_line])))
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": [
                    {
                        "uri": uri,
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": col_utf16(lines[0], min(3, len(lines[0])))},
                        },
                    },
                    {
                        "uri": uri,
                        "range": {
                            "start": {"line": second_line, "character": 0},
                            "end": {"line": second_line, "character": second_end},
                        },
                    },
                ],
            }
        )
        return

    if method == "textDocument/documentHighlight":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        highlights = []
        for li, line in enumerate(split_lines(doc["text"])):
            start = 0
            kind = 1
            while True:
                idx = line.find("highlight_me", start)
                if idx < 0:
                    break
                end = idx + len("highlight_me")
                highlights.append({
                    "range": {
                        "start": {"line": li, "character": col_utf16(line, idx)},
                        "end": {"line": li, "character": col_utf16(line, end)},
                    },
                    "kind": kind,
                })
                kind = 2
                start = end
        send({"jsonrpc": "2.0", "id": mid, "result": highlights})
        return

    if method == "textDocument/documentLink":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        links = []
        for li, line in enumerate(split_lines(doc["text"])):
            idx = line.find("LINK")
            if idx < 0:
                continue
            target = os.path.join(os.path.dirname(uri_to_path(uri)), "linked.py")
            links.append({
                "range": {
                    "start": {"line": li, "character": col_utf16(line, idx)},
                    "end": {"line": li, "character": col_utf16(line, idx + len("LINK"))},
                },
                "target": path_to_uri(target),
                "tooltip": "Open linked file",
            })
        send({"jsonrpc": "2.0", "id": mid, "result": links})
        return

    if method == "textDocument/linkedEditingRange":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        lines = split_lines(doc["text"])
        line_no = params.get("position", {}).get("line", 0)
        character = params.get("position", {}).get("character", 0)
        line = lines[line_no] if 0 <= line_no < len(lines) else ""
        idx = utf16_to_index(line, character)
        if idx is None:
            idx = 0
        if idx >= len(line):
            idx = max(0, len(line) - 1)
        if not line or not (line[idx].isalnum() or line[idx] == "_"):
            log(f"linked-editing:{line_no}:{character}:none:0")
            send({"jsonrpc": "2.0", "id": mid, "result": None})
            return
        start = idx
        while start > 0 and (line[start - 1].isalnum() or line[start - 1] == "_"):
            start -= 1
        end = idx
        while end < len(line) and (line[end].isalnum() or line[end] == "_"):
            end += 1
        word = line[start:end]
        ranges = []
        for li, text_line in enumerate(lines):
            cursor = 0
            while True:
                found = text_line.find(word, cursor)
                if found < 0:
                    break
                after = found + len(word)
                before_ok = found == 0 or not (text_line[found - 1].isalnum() or text_line[found - 1] == "_")
                after_ok = after >= len(text_line) or not (text_line[after].isalnum() or text_line[after] == "_")
                if before_ok and after_ok:
                    ranges.append({
                        "start": {"line": li, "character": col_utf16(text_line, found)},
                        "end": {"line": li, "character": col_utf16(text_line, after)},
                    })
                cursor = found + 1
        log(f"linked-editing:{line_no}:{character}:{word}:{len(ranges)}")
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "ranges": ranges,
                "wordPattern": "^[A-Za-z_][A-Za-z0-9_]*$",
            },
        })
        return

    if method == "textDocument/selectionRange":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        lines = split_lines(doc["text"])
        results = []
        for position in params.get("positions", []):
            line_no = position.get("line", 0)
            character = position.get("character", 0)
            line = lines[line_no] if 0 <= line_no < len(lines) else ""
            idx = utf16_to_index(line, character)
            if idx is None:
                idx = 0
            start = idx
            end = idx
            while start > 0 and (line[start - 1].isalnum() or line[start - 1] == "_"):
                start -= 1
            while end < len(line) and (line[end].isalnum() or line[end] == "_"):
                end += 1
            if start == end:
                end = min(len(line), start + 1)
            last_line = max(0, len(lines) - 1)
            last_len = len(lines[last_line]) if lines else 0
            chain = {
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": last_line, "character": col_utf16(lines[last_line], last_len) if lines else 0},
                },
                "parent": {
                    "range": {
                        "start": {"line": line_no, "character": 0},
                        "end": {"line": line_no, "character": col_utf16(line, len(line))},
                    },
                    "parent": {
                        "range": {
                            "start": {"line": line_no, "character": col_utf16(line, start)},
                            "end": {"line": line_no, "character": col_utf16(line, end)},
                        }
                    },
                },
            }
            # Inner-most node is the word, matching SelectionRange.parent nesting.
            results.append({
                "range": {
                    "start": {"line": line_no, "character": col_utf16(line, start)},
                    "end": {"line": line_no, "character": col_utf16(line, end)},
                },
                "parent": {
                    "range": {
                        "start": {"line": line_no, "character": 0},
                        "end": {"line": line_no, "character": col_utf16(line, len(line))},
                    },
                    "parent": {
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": last_line, "character": col_utf16(lines[last_line], last_len) if lines else 0},
                        }
                    },
                },
            })
        send({"jsonrpc": "2.0", "id": mid, "result": results})
        return

    if method == "textDocument/prepareCallHierarchy":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        position = params.get("position", {})
        ident = identifier_at(
            doc["text"], position.get("line", 0), position.get("character", 0)
        )
        item = None
        if ident is not None:
            item = call_item_for_name(uri, doc["text"], ident[0])
        log(
            "hierarchy-prepare-call:"
            + (item["name"] if item else "none")
            + f":{position.get('line', 0)}:{position.get('character', 0)}"
        )
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": [item] if item is not None else None,
            }
        )
        return

    if method == "callHierarchy/incomingCalls":
        item = params.get("item") or {}
        name = (item.get("data") or {}).get("name") or item.get("name", "")
        uri = item.get("uri", "")
        doc = DOCS.get(uri, {"text": ""})
        result = call_incoming(uri, doc["text"], name)
        log(f"hierarchy-incoming:{name}:{len(result)}")
        send({"jsonrpc": "2.0", "id": mid, "result": result})
        return

    if method == "callHierarchy/outgoingCalls":
        item = params.get("item") or {}
        name = (item.get("data") or {}).get("name") or item.get("name", "")
        uri = item.get("uri", "")
        doc = DOCS.get(uri, {"text": ""})
        result = call_outgoing(uri, doc["text"], name)
        log(f"hierarchy-outgoing:{name}:{len(result)}")
        send({"jsonrpc": "2.0", "id": mid, "result": result})
        return

    if method == "textDocument/prepareTypeHierarchy":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        position = params.get("position", {})
        ident = identifier_at(
            doc["text"], position.get("line", 0), position.get("character", 0)
        )
        item = None
        if ident is not None:
            item = class_item_for_name(uri, doc["text"], ident[0])
        log(
            "hierarchy-prepare-type:"
            + (item["name"] if item else "none")
            + f":{position.get('line', 0)}:{position.get('character', 0)}"
        )
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": [item] if item is not None else None,
            }
        )
        return

    if method == "typeHierarchy/supertypes":
        item = params.get("item") or {}
        name = (item.get("data") or {}).get("name") or item.get("name", "")
        uri = item.get("uri", "")
        doc = DOCS.get(uri, {"text": ""})
        bases = class_bases(doc["text"], name) or []
        result = [
            class_item_for_name(uri, doc["text"], base)
            for base in bases
            if class_item_for_name(uri, doc["text"], base) is not None
        ]
        log(f"hierarchy-supertypes:{name}:{len(result)}")
        send({"jsonrpc": "2.0", "id": mid, "result": result})
        return

    if method == "typeHierarchy/subtypes":
        item = params.get("item") or {}
        name = (item.get("data") or {}).get("name") or item.get("name", "")
        uri = item.get("uri", "")
        doc = DOCS.get(uri, {"text": ""})
        subtypes = []
        for line in split_lines(doc["text"]):
            match = re.match(r"\s*class\s+([A-Za-z_][A-Za-z0-9_]*)", line)
            if not match:
                continue
            candidate = match.group(1)
            bases = class_bases(doc["text"], candidate) or []
            if name in bases:
                sub = class_item_for_name(uri, doc["text"], candidate)
                if sub is not None:
                    subtypes.append(sub)
        log(f"hierarchy-subtypes:{name}:{len(subtypes)}")
        send({"jsonrpc": "2.0", "id": mid, "result": subtypes})
        return

    if method == "textDocument/codeAction":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": [
                    {
                        "title": "Replace with FORMATTED",
                        "kind": "quickfix",
                        "isPreferred": True,
                        "edit": {
                            "documentChanges": [
                                {
                                    "textDocument": {"uri": uri, "version": doc.get("version", 0)},
                                    "edits": replace_edits(doc["text"], "fmt_me", "FORMATTED"),
                                }
                            ]
                        },
                    },
                    {
                        "title": "Run Mock Command",
                        "kind": "quickfix",
                        "command": "mock.run",
                        "arguments": ["mock-arg"],
                    },
                    {
                        "title": "Resolve Replacement",
                        "kind": "quickfix",
                        "data": {"id": "resolve-replacement"},
                    },
                ],
            }
        )
        return

    if method == "codeAction/resolve":
        data = params.get("data")
        log("code-action-resolve:" + json.dumps(data, sort_keys=True))
        uri = None
        for doc_uri in DOCS:
            if "resolve_me" in DOCS[doc_uri].get("text", ""):
                uri = doc_uri
                break
        if uri is None:
            send({"jsonrpc": "2.0", "id": mid, "result": params})
            return
        doc = DOCS[uri]
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "title": params.get("title", "Resolve Replacement"),
                    "kind": params.get("kind"),
                    "edit": {
                        "documentChanges": [
                            {
                                "textDocument": {"uri": uri, "version": doc.get("version", 0)},
                                "edits": replace_edits(doc["text"], "resolve_me", "RESOLVED"),
                            }
                        ]
                    },
                },
            }
        )
        return

    if method == "textDocument/foldingRange":
        log("request:textDocument/foldingRange")
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        lines = split_lines(doc["text"])
        ranges = []
        for li, line in enumerate(lines):
            if not line.startswith("def ") or not line.rstrip().endswith(":"):
                continue
            end = li
            j = li + 1
            while j < len(lines):
                if lines[j].startswith("    ") or lines[j].strip() == "":
                    end = j
                    j += 1
                else:
                    break
            while end > li and lines[end].strip() == "":
                end -= 1
            if end > li:
                ranges.append({"startLine": li, "endLine": end, "kind": "region"})
        send({"jsonrpc": "2.0", "id": mid, "result": ranges})
        return

    if method == "textDocument/semanticTokens/full":
        log("request:textDocument/semanticTokens/full")
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        encoded = semantic_token_data(doc["text"])
        result_id = "mock-" + str(doc.get("version", 0))
        SEMANTIC_RESULTS[uri] = {"resultId": result_id, "data": encoded}
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "resultId": result_id,
                "data": encoded,
            },
        })
        return

    if method == "textDocument/semanticTokens/full/delta":
        previous_id = str(params.get("previousResultId", ""))
        log(
            "request:textDocument/semanticTokens/full/delta:"
            + previous_id
        )
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        encoded = semantic_token_data(doc["text"])
        result_id = "mock-" + str(doc.get("version", 0))
        previous = SEMANTIC_RESULTS.get(uri)
        if previous is None or previous["resultId"] != previous_id:
            log("delta-fallback-full")
            SEMANTIC_RESULTS[uri] = {"resultId": result_id, "data": encoded}
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"resultId": result_id, "data": encoded},
            })
            return
        edits = semantic_delta_edits(previous["data"], encoded)
        log(f"delta-edits:{len(edits)}:{len(encoded)}")
        SEMANTIC_RESULTS[uri] = {"resultId": result_id, "data": encoded}
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {"resultId": result_id, "edits": edits},
        })
        return

    if method == "textDocument/inlayHint":
        log("request:textDocument/inlayHint")
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        hints = []
        for li, line in enumerate(split_lines(doc["text"])):
            if "let " in line:
                hints.append({
                    "position": {"line": li, "character": col_utf16(line, len(line))},
                    "label": [{"value": ": "}, {"value": "i32"}],
                    "kind": 1,
                    "paddingLeft": True,
                    "paddingRight": True,
                    "tooltip": {"kind": "markdown", "value": "Inferred type"},
                })
            if "hint_fix" in line:
                hints.append({
                    "position": {"line": li, "character": col_utf16(line, len(line))},
                    "label": ": fix",
                    "kind": 1,
                    "paddingLeft": True,
                    "textEdits": replace_edits(doc["text"], "hint_fix", "HINT_FIXED"),
                })
            if "hint_resolve" in line:
                hints.append({
                    "position": {"line": li, "character": col_utf16(line, len(line))},
                    "label": ": resolve",
                    "kind": 2,
                    "paddingRight": True,
                    "data": {"id": "resolve-hint"},
                })
            if "wrapme" in line:
                col = line.find("wrapme") + 3
                hints.append({
                    "position": {"line": li, "character": col_utf16(line, col)},
                    "label": ": HINT",
                    "kind": 1,
                    "paddingLeft": True,
                    "paddingRight": True,
                })
        send({"jsonrpc": "2.0", "id": mid, "result": hints})
        return

    if method == "inlayHint/resolve":
        log("inlay-hint-resolve:" + json.dumps(params.get("data"), sort_keys=True))
        uri = None
        for doc_uri in DOCS:
            if "hint_resolve" in DOCS[doc_uri].get("text", ""):
                uri = doc_uri
                break
        result = {
            "position": params.get("position"),
            "label": params.get("label", ": resolve"),
        }
        if params.get("kind") is not None:
            result["kind"] = params.get("kind")
        if uri is not None:
            result["textEdits"] = replace_edits(DOCS[uri]["text"], "hint_resolve", "HINT_RESOLVED")
        send({"jsonrpc": "2.0", "id": mid, "result": result})
        return

    if method == "textDocument/codeLens":
        log("request:textDocument/codeLens")
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        lenses = []
        for li, line in enumerate(split_lines(doc["text"])):
            if line.startswith("fn "):
                name = line[3:].split("(")[0].strip() or "demo"
                start = line.find(name)
                end = start + len(name)
                lens_range = {
                    "start": {"line": li, "character": col_utf16(line, start)},
                    "end": {"line": li, "character": col_utf16(line, end)},
                }
                if name == "resolve_me":
                    lenses.append({
                        "range": lens_range,
                        "data": {"name": name},
                    })
                else:
                    lenses.append({
                        "range": lens_range,
                        "command": {
                            "title": "Run " + name,
                            "command": "mock.run",
                            "arguments": ["lens", name],
                        },
                    })
        send({"jsonrpc": "2.0", "id": mid, "result": lenses})
        return

    if method == "codeLens/resolve":
        data = params.get("data") or {}
        log("code-lens-resolve:" + json.dumps(data, sort_keys=True))
        name = data.get("name", "demo")
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "range": params.get("range"),
                "command": {
                    "title": "Resolved lens " + str(name),
                    "command": "mock.run",
                    "arguments": ["lens-resolved", name],
                },
            },
        })
        return

    if method == "workspace/executeCommand":
        command = params.get("command", "")
        arguments = params.get("arguments", [])
        log("command:" + str(command) + ":" + json.dumps(arguments))
        if command == "mock.run" and "refresh" in arguments:
            for rid, method_name in (
                (910, "workspace/semanticTokens/refresh"),
                (911, "workspace/inlayHint/refresh"),
                (912, "workspace/codeLens/refresh"),
                (913, "workspace/foldingRange/refresh"),
            ):
                send({"jsonrpc": "2.0", "id": rid, "method": method_name})
                log("refresh-sent:" + method_name)
        send({"jsonrpc": "2.0", "id": mid, "result": None})
        return

    if method == "shutdown":
        send({"jsonrpc": "2.0", "id": mid, "result": None})
        return

    if method == "exit":
        sys.exit(0)

    if mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": None})


def main():
    while True:
        msg = read_msg()
        if msg is None:
            return
        try:
            handle(msg)
        except Exception as exc:  # keep the server alive for assertions elsewhere
            log(f"mock error: {exc!r}")


if __name__ == "__main__":
    main()
