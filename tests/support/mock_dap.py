#!/usr/bin/env python3
"""Tiny DAP adapter used by bucode's debugger integration tests.

Speaks Content-Length framed JSON on stdin/stdout. It launches a fake
"program" that pauses on the requested breakpoint (or on entry), exposes stack
frames/scopes/variables, advances one line on next/stepIn/stepOut, evaluates a
couple of expressions, and finishes on continue.
"""

import json
import os
import sys

inp = sys.stdin.buffer
out = sys.stdout.buffer
seq = 0


def send(msg):
    global seq
    seq += 1
    msg["seq"] = seq
    data = json.dumps(msg).encode("utf-8")
    out.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii"))
    out.write(data)
    out.flush()


def respond(req, success=True, body=None, message=None):
    msg = {
        "type": "response",
        "request_seq": req.get("seq", 0),
        "success": success,
        "command": req.get("command", ""),
    }
    if body is not None:
        msg["body"] = body
    if message is not None:
        msg["message"] = message
    send(msg)


def event(name, body=None):
    msg = {"type": "event", "event": name}
    if body is not None:
        msg["body"] = body
    send(msg)


def read_message():
    headers = {}
    while True:
        line = inp.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        key, _, value = line.decode("ascii", "replace").partition(":")
        headers[key.strip().lower()] = value.strip()
    length = int(headers.get("content-length", "0"))
    if length <= 0:
        return None
    body = inp.read(length)
    return json.loads(body.decode("utf-8"))


launch_args = {}
breakpoint_lines = []
current_line = 3
program_path = ""
terminated = False


def source_obj():
    path = program_path or "mock_program.py"
    return {"name": os.path.basename(path), "path": path}


def local_variables():
    return [
        {"name": "message", "value": "'hello'", "type": "str", "variablesReference": 0},
        {"name": "total", "value": str(current_line - 1), "type": "int", "variablesReference": 0},
        {"name": "idx", "value": str(max(0, current_line - 3)), "type": "int", "variablesReference": 0},
    ]


while True:
    req = read_message()
    if req is None:
        break
    if req.get("type") != "request":
        continue
    cmd = req.get("command", "")
    args = req.get("arguments") or {}
    if cmd == "initialize":
        respond(
            req,
            body={
                "supportsConfigurationDoneRequest": True,
                "supportsEvaluateForHovers": True,
                "supportsSetVariable": False,
                "supportsTerminateRequest": True,
            },
        )
    elif cmd == "launch" or cmd == "attach":
        launch_args = args
        program_path = os.path.realpath(args.get("program", "")) if args.get("program") else ""
        respond(req)
        event("output", {"category": "console", "output": "Mock debug adapter launched\n"})
        event("initialized", {})
    elif cmd == "setBreakpoints":
        source = args.get("source") or {}
        lines = [bp.get("line") for bp in args.get("breakpoints", [])]
        lines = [int(line) for line in lines if line is not None]
        if lines:
            breakpoint_lines = lines
        if not program_path and source.get("path"):
            program_path = os.path.realpath(source["path"])
        respond(
            req,
            body={
                "breakpoints": [
                    {"verified": True, "line": line, "source": source} for line in lines
                ]
            },
        )
        event("output", {"category": "console", "output": f"Set breakpoints: lines={lines}\n"})
    elif cmd == "setExceptionBreakpoints":
        respond(req, body={"breakpoints": []})
    elif cmd == "configurationDone":
        respond(req)
        if launch_args.get("noDebug"):
            event("output", {"category": "stdout", "output": "Running without debugging\n"})
            event("exited", {"exitCode": 0})
            event("terminated", {})
            terminated = True
            break
        current_line = breakpoint_lines[0] if breakpoint_lines else 2
        reason = "breakpoint" if breakpoint_lines else "entry"
        event(
            "output",
            {
                "category": "console",
                "output": f"Paused at mock line {current_line} ({reason})\n",
            },
        )
        event(
            "stopped",
            {
                "reason": reason,
                "threadId": 1,
                "allThreadsStopped": True,
                "description": "Paused on breakpoint"
                if reason == "breakpoint"
                else "Paused on entry",
            },
        )
    elif cmd == "threads":
        respond(req, body={"threads": [{"id": 1, "name": "MainThread"}]})
    elif cmd == "stackTrace":
        respond(
            req,
            body={
                "stackFrames": [
                    {
                        "id": 1,
                        "name": "mock_main",
                        "source": source_obj(),
                        "line": current_line,
                        "column": 1,
                    },
                    {
                        "id": 2,
                        "name": "<module>",
                        "source": source_obj(),
                        "line": 1,
                        "column": 1,
                    },
                ],
                "totalFrames": 2,
            },
        )
    elif cmd == "scopes":
        frame_id = args.get("frameId", 1)
        if frame_id == 2:
            respond(
                req,
                body={
                    "scopes": [
                        {"name": "Module", "variablesReference": 2000, "expensive": False},
                        {"name": "Global", "variablesReference": 2001, "expensive": False},
                    ]
                },
            )
        else:
            respond(
                req,
                body={
                    "scopes": [
                        {"name": "Local", "variablesReference": 1000, "expensive": False},
                        {"name": "Global", "variablesReference": 1001, "expensive": False},
                    ]
                },
            )
    elif cmd == "variables":
        ref = args.get("variablesReference", 0)
        if ref == 1000:
            variables = local_variables()
        elif ref == 1001:
            variables = [
                {"name": "__name__", "value": "'__main__'", "type": "str", "variablesReference": 0}
            ]
        elif ref == 2000:
            variables = [
                {
                    "name": "__file__",
                    "value": repr(program_path or "mock_program.py"),
                    "type": "str",
                    "variablesReference": 0,
                }
            ]
        elif ref == 2001:
            variables = [
                {"name": "__name__", "value": "'__main__'", "type": "str", "variablesReference": 0}
            ]
        else:
            variables = []
        respond(req, body={"variables": variables})
    elif cmd in ("next", "stepIn", "stepOut"):
        respond(req)
        current_line += 1
        event(
            "output",
            {"category": "console", "output": f"Stepped to line {current_line}\n"},
        )
        event(
            "stopped",
            {
                "reason": "step",
                "threadId": 1,
                "allThreadsStopped": True,
                "description": "Paused on step",
            },
        )
    elif cmd == "continue":
        respond(req, body={"allThreadsContinued": True})
        event("continued", {"threadId": 1, "allThreadsContinued": True})
        event("output", {"category": "stdout", "output": "Program finished\n"})
        event("exited", {"exitCode": 0})
        event("terminated", {})
        terminated = True
        break
    elif cmd == "pause":
        respond(req)
        event(
            "stopped",
            {
                "reason": "pause",
                "threadId": 1,
                "allThreadsStopped": True,
                "description": "Paused",
            },
        )
    elif cmd == "evaluate":
        expr = str(args.get("expression", "")).strip()
        if expr.replace(" ", "") == "1+1":
            result = "2"
        elif expr == "message":
            result = "'hello'"
        else:
            result = f"<{expr}>"
        respond(req, body={"result": result, "variablesReference": 0})
    elif cmd == "disconnect":
        respond(req)
        break
    elif cmd in ("terminate",):
        respond(req)
        event("exited", {"exitCode": 0})
        event("terminated", {})
        break
    else:
        respond(req)
