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
- textDocument/references (all word occurrences in the document)
- textDocument/prepareRename + textDocument/rename (WorkspaceEdit changes)
- textDocument/codeAction (quickfix replacing ERROR with FIXED)
- workspace/symbol (functions across open documents matching the query)
- workspace/configuration server->client request right after initialized
"""
import json
import sys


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


DOCS = {}


def utf16_col(line, ch):
    units = 0
    for i, c in enumerate(line):
        if units >= ch:
            return i
        units += 2 if ord(c) > 0xFFFF else 1
    return len(line)


def col_utf16(line, idx):
    return sum(2 if ord(c) > 0xFFFF else 1 for c in line[:idx])


def word_at(doc, line_no, character):
    """Return (word, start_char, end_char, line) for the word at an LSP pos."""
    lines = doc["text"].split("\n")
    if line_no >= len(lines):
        return "", 0, 0, ""
    line = lines[line_no]
    idx = utf16_col(line, character)
    is_word = lambda c: c.isalnum() or c == "_"
    if idx < len(line) and is_word(line[idx]):
        start = idx
        end = idx + 1
    elif idx > 0 and is_word(line[idx - 1]):
        start = idx - 1
        end = idx
    else:
        return "", 0, 0, line
    while start > 0 and is_word(line[start - 1]):
        start -= 1
    while end < len(line) and is_word(line[end]):
        end += 1
    return line[start:end], start, end, line


def find_word_spans(text, word):
    """Yield (line_no, start_char, end_char) for whole-word occurrences."""
    spans = []
    for li, line in enumerate(text.split("\n")):
        start = 0
        while True:
            idx = line.find(word, start)
            if idx < 0:
                break
            before_ok = idx == 0 or not (line[idx - 1].isalnum() or line[idx - 1] == "_")
            after = idx + len(word)
            after_ok = after >= len(line) or not (line[after].isalnum() or line[after] == "_")
            if before_ok and after_ok:
                spans.append((li, idx, after))
            start = idx + max(1, len(word))
    return spans


def collect_document_symbols(uri, doc):
    out = []
    for li, line in enumerate(doc["text"].split("\n")):
        stripped = line.lstrip()
        if stripped.startswith("def ") or stripped.startswith("fn "):
            name = (
                stripped.split()[1].split("(")[0].rstrip(":")
                if len(stripped.split()) > 1
                else "symbol"
            )
            col = line.find(name)
            out.append(
                {
                    "name": name,
                    "kind": 12,
                    "uri": uri,
                    "range": {
                        "start": {"line": li, "character": 0},
                        "end": {"line": li, "character": col_utf16(line, len(line))},
                    },
                    "selectionRange": {
                        "start": {"line": li, "character": col_utf16(line, max(col, 0))},
                        "end": {"line": li, "character": col_utf16(line, max(col, 0) + len(name))},
                    },
                }
            )
    return out


def apply_change(text, change):
    if "range" not in change or change["range"] is None:
        return change["text"]
    r = change["range"]
    lines = text.split("\n")
    sl, el = r["start"]["line"], r["end"]["line"]
    sc, ec = r["start"]["character"], r["end"]["character"]
    # Clamp to current document (tests may edit quickly).
    sl = min(sl, len(lines) - 1)
    el = min(el, len(lines) - 1)
    sci = utf16_col(lines[sl], sc)
    eci = utf16_col(lines[el], ec)
    before = lines[:sl] + [lines[sl][:sci]]
    after = [lines[el][eci:]] + lines[el + 1 :]
    joined = "\n".join(before) + change["text"] + "\n".join(after)
    return joined


def publish(uri):
    doc = DOCS.get(uri)
    if not doc:
        return
    diags = []
    for li, line in enumerate(doc["text"].split("\n")):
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
        return

    if method == "initialize":
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "capabilities": {
                        "textDocumentSync": {"openClose": True, "change": 2, "save": {"includeText": False}},
                        "completionProvider": {"triggerCharacters": ["."]},
                        "hoverProvider": True,
                        "definitionProvider": True,
                        "referencesProvider": True,
                        "renameProvider": {"prepareProvider": True},
                        "codeActionProvider": True,
                        "workspaceSymbolProvider": True,
                        "documentFormattingProvider": True,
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
        DOCS[td["uri"]] = {"text": td["text"], "version": td.get("version", 0)}
        publish(td["uri"])
        return

    if method == "textDocument/didChange":
        uri = params["textDocument"]["uri"]
        doc = DOCS.setdefault(uri, {"text": "", "version": 0})
        for change in params.get("contentChanges", []):
            doc["text"] = apply_change(doc["text"], change)
        doc["version"] = params["textDocument"].get("version", doc["version"])
        publish(uri)
        return

    if method == "textDocument/didSave":
        return

    if method == "textDocument/didClose":
        uri = params["textDocument"]["uri"]
        DOCS.pop(uri, None)
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "diagnostics": []}})
        return

    if method == "textDocument/completion":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        line_no = params["position"]["line"]
        lines = doc["text"].split("\n")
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
        send({"jsonrpc": "2.0", "id": mid, "result": {"isIncomplete": False, "items": items}})
        return

    if method == "textDocument/hover":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        line_no = params["position"]["line"]
        lines = doc["text"].split("\n")
        line = lines[line_no] if line_no < len(lines) else ""
        value = f"```\n{line}\n```\n\nline {line_no + 1} of `{uri.rsplit('/', 1)[-1]}`"
        send({"jsonrpc": "2.0", "id": mid, "result": {"contents": {"kind": "markdown", "value": value}}})
        return

    if method == "textDocument/documentSymbol":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        raw = collect_document_symbols(uri, doc)
        symbols = []
        for sym in raw:
            symbols.append({
                "name": sym["name"],
                "kind": sym["kind"],
                "range": sym["range"],
                "selectionRange": sym["selectionRange"],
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

    if method == "textDocument/prepareRename":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        pos = params["position"]
        word, start, end, _ = word_at(doc, pos["line"], pos["character"])
        if not word:
            send({"jsonrpc": "2.0", "id": mid, "result": None})
            return
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "range": {
                        "start": {"line": pos["line"], "character": start},
                        "end": {"line": pos["line"], "character": end},
                    },
                    "placeholder": word,
                },
            }
        )
        return

    if method == "textDocument/rename":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        pos = params["position"]
        new_name = params.get("newName", "")
        word, _, _, _ = word_at(doc, pos["line"], pos["character"])
        if not word or not new_name or new_name == "INVALID":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": mid,
                    "error": {"code": -32602, "message": "invalid rename"},
                }
            )
            return
        edits = []
        for li, start, end in find_word_spans(doc["text"], word):
            edits.append(
                {
                    "range": {
                        "start": {"line": li, "character": start},
                        "end": {"line": li, "character": end},
                    },
                    "newText": new_name,
                }
            )
        send({"jsonrpc": "2.0", "id": mid, "result": {"changes": {uri: edits}}})
        return

    if method == "textDocument/references":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        pos = params["position"]
        word, _, _, _ = word_at(doc, pos["line"], pos["character"])
        locations = []
        if word:
            for li, start, end in find_word_spans(doc["text"], word):
                locations.append(
                    {
                        "uri": uri,
                        "range": {
                            "start": {"line": li, "character": start},
                            "end": {"line": li, "character": end},
                        },
                    }
                )
        send({"jsonrpc": "2.0", "id": mid, "result": locations})
        return

    if method == "textDocument/codeAction":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        actions = []
        if "ERROR" in doc["text"]:
            edits = []
            for li, start, end in find_word_spans(doc["text"], "ERROR"):
                edits.append(
                    {
                        "range": {
                            "start": {"line": li, "character": start},
                            "end": {"line": li, "character": end},
                        },
                        "newText": "FIXED",
                    }
                )
            actions.append(
                {
                    "title": "Mock: Replace ERROR with FIXED",
                    "kind": "quickfix",
                    "isPreferred": True,
                    "edit": {"changes": {uri: edits}},
                }
            )
        actions.append(
            {
                "title": "Mock: Run workspace command",
                "kind": "refactor",
                "command": {
                    "title": "Mock: Run workspace command",
                    "command": "mock.fixAll",
                    "arguments": [uri],
                },
            }
        )
        send({"jsonrpc": "2.0", "id": mid, "result": actions})
        return

    if method == "workspace/symbol":
        query = (params.get("query") or "").strip().lower()
        results = []
        for uri, doc in DOCS.items():
            for sym in collect_document_symbols(uri, doc):
                if query and query not in sym["name"].lower():
                    continue
                results.append(
                    {
                        "name": sym["name"],
                        "kind": sym["kind"],
                        "containerName": uri.rsplit("/", 1)[-1],
                        "location": {
                            "uri": uri,
                            "range": sym["selectionRange"],
                        },
                    }
                )
        send({"jsonrpc": "2.0", "id": mid, "result": results})
        return

    if method == "textDocument/formatting":
        uri = params["textDocument"]["uri"]
        doc = DOCS.get(uri, {"text": ""})
        lines = doc["text"].split("\n")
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
