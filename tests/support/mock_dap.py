#!/usr/bin/env python3
"""Deterministic mock Debug Adapter Protocol server for bucode tests.

Speaks DAP over stdin/stdout (Content-Length framing). It models a tiny
program whose execution stops on entry, at a breakpoint after continue, and
after step requests. Requests are appended as JSON lines to $MOCK_DAP_LOG so
tests can assert the exact protocol conversation (launch arguments, resolved
variables, breakpoints, evaluate, disconnect).

Frames reported for stackTrace:
  frame 100: "main"   at program:stop_line
  frame 101: "helper" at program:stop_line + 2
Locals scope (variablesReference 1000) has x = "42" (int) and name = "mock".
evaluate returns 43 for "x + 1", 84 for "x * 2", "42" for "x" and an error
for "boom".
"""
import json
import os
import sys
import time

SEQ = 0
LOG_PATH = os.environ.get("MOCK_DAP_LOG")
STATE = {
    "program": "",
    "configured": False,
    "stop_line": 2,
    "is_attach": False,
    "quit": False,
}


def log(event, data=None):
    if not LOG_PATH:
        return
    record = {"event": event}
    if data is not None:
        record["data"] = data
    try:
        with open(LOG_PATH, "a", encoding="utf-8") as file:
            file.write(json.dumps(record, sort_keys=True) + "\n")
    except OSError:
        pass


def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        text = line.decode("utf-8")
        if text in ("\r\n", "\n"):
            break
        key, _, value = text.partition(":")
        headers[key.strip().lower()] = value.strip()
    length = int(headers.get("content-length", "0"))
    data = sys.stdin.buffer.read(length)
    if not data:
        return None
    return json.loads(data.decode("utf-8"))


def send(obj):
    global SEQ
    SEQ += 1
    obj = dict(obj)
    obj["seq"] = SEQ
    data = json.dumps(obj, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii"))
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()


def respond(req, body=None, success=True, message=None):
    msg = {
        "type": "response",
        "request_seq": req.get("seq", 0),
        "success": success,
        "command": req.get("command", ""),
    }
    if message is not None:
        msg["message"] = message
    if body is not None:
        msg["body"] = body
    send(msg)


def event(name, body=None):
    msg = {"type": "event", "event": name}
    if body is not None:
        msg["body"] = body
    send(msg)


def emit_stopped(reason):
    event(
        "stopped",
        {
            "reason": reason,
            "description": f"Paused on {reason}",
            "threadId": 1,
            "allThreadsStopped": True,
            "hitBreakpointIds": [1],
        },
    )


def stack_frames():
    program = STATE["program"]
    stop = STATE["stop_line"]
    frames = [
        {
            "id": 100,
            "name": "main",
            "source": {"name": os.path.basename(program) if program else "main", "path": program},
            "line": stop,
            "column": 1,
        },
        {
            "id": 101,
            "name": "helper",
            "source": {"name": os.path.basename(program) if program else "main", "path": program},
            "line": min(stop + 2, 12),
            "column": 1,
        },
    ]
    return frames


def evaluate_result(expression):
    expression = (expression or "").strip()
    if expression == "boom":
        return None
    values = {
        "x": ("42", "int"),
        "x + 1": ("43", "int"),
        "x * 2": ("84", "int"),
        "name": ('"mock"', "str"),
        "x == 42": ("True", "bool"),
    }
    if expression in values:
        value, typ = values[expression]
        return {"result": value, "type": typ, "variablesReference": 0}
    if expression.startswith("echo:"):
        return {"result": expression[5:], "type": "str", "variablesReference": 0}
    return {"result": "0", "type": "int", "variablesReference": 0}


def handle(req):
    command = req.get("command", "")
    args = req.get("arguments") or {}
    if command == "initialize":
        log("initialize", {"adapterID": args.get("adapterID")})
        respond(
            req,
            {
                "supportsConfigurationDoneRequest": True,
                "supportsEvaluateForHovers": True,
                "supportsTerminateRequest": True,
                "supportsSetVariable": False,
            },
        )
    elif command == "launch" or command == "attach":
        STATE["program"] = args.get("program", "")
        STATE["is_attach"] = command == "attach"
        STATE["stop_line"] = 2
        STATE["configured"] = False
        log(
            command,
            {
                "name": args.get("name"),
                "type": args.get("type"),
                "program": args.get("program"),
                "args": args.get("args"),
                "cwd": args.get("cwd"),
                "stopOnEntry": args.get("stopOnEntry"),
                "env": args.get("env"),
            },
        )
        event("initialized", {})
        respond(req, {})
    elif command == "setBreakpoints":
        source = args.get("source") or {}
        breakpoints = args.get("breakpoints") or []
        lines = [bp.get("line") for bp in breakpoints]
        log("setBreakpoints", {"path": source.get("path"), "lines": lines})
        respond(
            req,
            {
                "breakpoints": [
                    {
                        "id": i + 1,
                        "verified": True,
                        "line": bp.get("line"),
                        "source": {"path": source.get("path")},
                    }
                    for i, bp in enumerate(breakpoints)
                ]
            },
        )
    elif command == "setExceptionBreakpoints":
        log("setExceptionBreakpoints", {"filters": args.get("filters") or []})
        respond(req, {"breakpoints": []})
    elif command == "configurationDone":
        log("configurationDone")
        respond(req, {})
        STATE["configured"] = True
        event("output", {"category": "stdout", "output": "hello from mock\n"})
        emit_stopped("entry")
    elif command == "threads":
        log("threads")
        respond(req, {"threads": [{"id": 1, "name": "Main Thread"}]})
    elif command == "stackTrace":
        log("stackTrace", {"threadId": args.get("threadId")})
        frames = stack_frames()
        respond(req, {"stackFrames": frames, "totalFrames": len(frames)})
    elif command == "scopes":
        log("scopes", {"frameId": args.get("frameId")})
        respond(
            req,
            {
                "scopes": [
                    {"name": "Locals", "variablesReference": 1000, "expensive": False},
                    {"name": "Globals", "variablesReference": 1001, "expensive": False},
                ]
            },
        )
    elif command == "variables":
        ref = args.get("variablesReference")
        log("variables", {"variablesReference": ref})
        if ref == 1000:
            variables = [
                {"name": "x", "value": "42", "type": "int", "variablesReference": 0, "evaluateName": "x"},
                {"name": "name", "value": '"mock"', "type": "str", "variablesReference": 0, "evaluateName": "name"},
            ]
        elif ref == 1001:
            variables = [
                {"name": "GLOBAL", "value": "true", "type": "bool", "variablesReference": 0},
            ]
        else:
            variables = []
        respond(req, {"variables": variables})
    elif command == "evaluate":
        expression = args.get("expression", "")
        context = args.get("context")
        log(
            "evaluate",
            {
                "expression": expression,
                "frameId": args.get("frameId"),
                "context": context,
            },
        )
        result = evaluate_result(expression)
        if result is None:
            respond(req, None, success=False, message="NameError: boom")
        else:
            respond(req, result)
    elif command == "continue":
        log("continue", {"threadId": args.get("threadId")})
        respond(req, {"allThreadsContinued": True})
        event("continued", {"threadId": 1, "allThreadsContinued": True})
        STATE["stop_line"] = 4
        emit_stopped("breakpoint")
    elif command in ("next", "stepIn", "stepOut"):
        log(command, {"threadId": args.get("threadId")})
        respond(req, {})
        if command == "stepOut":
            STATE["stop_line"] = max(1, STATE["stop_line"] - 1)
        else:
            STATE["stop_line"] = min(11, STATE["stop_line"] + 1)
        emit_stopped("step")
    elif command == "pause":
        log("pause", {"threadId": args.get("threadId")})
        respond(req, {})
        emit_stopped("pause")
    elif command == "disconnect" or command == "terminate":
        log(command, {"restart": args.get("restart"), "terminateDebuggee": args.get("terminateDebuggee")})
        respond(req, {})
        event("terminated", {})
        event("exited", {"exitCode": 0})
        STATE["quit"] = True
        time.sleep(0.02)
    else:
        log("unsupported", {"command": command})
        respond(req, None, success=False, message=f"unsupported request: {command}")


def main():
    log("started", {"pid": os.getpid(), "env": os.environ.get("MOCK_DAP_MODE", "")})
    while not STATE["quit"]:
        msg = read_msg()
        if msg is None:
            break
        if msg.get("type") != "request":
            continue
        try:
            handle(msg)
        except Exception as error:  # pragma: no cover - diagnostic aid
            log("adapter-error", {"error": repr(error)})
            respond(msg, None, success=False, message=str(error))
    log("exit")


if __name__ == "__main__":
    main()
