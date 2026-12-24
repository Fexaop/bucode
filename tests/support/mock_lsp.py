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
        lines = doc["text"].split("\n")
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
