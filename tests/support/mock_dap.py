#!/usr/bin/env python3
"""Hybrid mock Debug Adapter Protocol server for bucode tests.

Two launch families are supported in one script:

* ``type: "mock"`` — the deterministic mock used by the DAP debugger and
  extension-host bridge tests.  It models a tiny program with frames 100/101
  (``main`` / ``helper``), ``Locals`` / ``Globals`` scopes (refs 1000/1001),
  variables ``x = 42`` and ``name = "mock"``, and expressions ``x + 1 = 43``,
  ``x * 2 = 84`` and an error for ``boom``.  Requests and lifecycle events are
  appended as JSON lines to ``$MOCK_DAP_LOG`` when that variable is set.
  Legacy scripted runs (those with ``$MOCK_DAP_LOG``) stop on entry first and
  continue to the first breakpoint; runs without the log (such as the
  extension bridge test) stop on the configured breakpoint immediately.

* ``type: "bucode-mock"`` — the tiny adapter used by the VS Code parity
  tests: ``mock_main`` / ``<module>`` frames, ``Local`` / ``Module`` scopes
  with refs 1000/2000, line-dependent ``total`` and the output strings
  ``Mock debug adapter launched``, ``Set breakpoints: lines=[...]``,
  ``Paused at mock line ...``, ``Program finished`` and
  ``Running without debugging``.
"""

import json
import os
import re
import socket
import sys
import time

SEQ = 0
STDIN = sys.stdin.buffer
STDOUT = sys.stdout.buffer
LOG_PATH = os.environ.get("MOCK_DAP_LOG")
MODE = None  # selected on launch: "mock" or "bucode-mock"

# Shared / bucode-mock state
launch_args = {}
breakpoint_lines = []
current_line = 3
program_path = ""

# "mock" adapter state
MOCK = {
    "program": "",
    "breakpoints": [],
    "stop_line": 2,
    "no_debug": False,
    "stop_on_entry": False,
    "legacy": bool(LOG_PATH),
    "repeat": 0,
    "quit": False,
    "overrides": {},
    "nested": False,
    "paged": False,
    "mixed": False,
    "namedPaged": False,
    "functionBreakpoints": [],
    "dataBreakpoints": [],
    "exceptionFilters": [],
    "reverseRun": None,
    "reverseStart": None,
    "customEvents": [],
}


def log(event_name, data=None):
    if not LOG_PATH:
        return
    record = {"event": event_name}
    if data is not None:
        record["data"] = data
    try:
        with open(LOG_PATH, "a", encoding="utf-8") as file:
            file.write(json.dumps(record, sort_keys=True) + "\n")
    except OSError:
        pass


def read_message():
    headers = {}
    while True:
        line = STDIN.readline()
        if not line:
            return None
        text = line.decode("utf-8", "replace")
        if text in ("\r\n", "\n"):
            break
        key, _, value = text.partition(":")
        headers[key.strip().lower()] = value.strip()
    length = int(headers.get("content-length", "0"))
    if length <= 0:
        return None
    data = STDIN.read(length)
    if not data:
        return None
    return json.loads(data.decode("utf-8"))


def send(obj):
    global SEQ
    SEQ += 1
    obj = dict(obj)
    obj["seq"] = SEQ
    data = json.dumps(obj, separators=(",", ":")).encode("utf-8")
    STDOUT.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii"))
    STDOUT.write(data)
    STDOUT.flush()
    return SEQ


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


def send_reverse_request(command, arguments):
    seq = send({"type": "request", "command": command, "arguments": arguments})
    log("reverseRequest", {"command": command, "arguments": arguments, "seq": seq})
    return seq


# ---------------------------------------------------------------------------
# type: "mock" — deterministic local debugger / extension bridge adapter
# ---------------------------------------------------------------------------


def mock_source_obj():
    path = MOCK["program"] or "mock_program.py"
    return {"name": os.path.basename(path), "path": path}


def mock_frames():
    stop = MOCK["stop_line"]
    return [
        {
            "id": 100,
            "name": "main",
            "source": mock_source_obj(),
            "line": stop,
            "column": 1,
        },
        {
            "id": 101,
            "name": "helper",
            "source": mock_source_obj(),
            "line": min(stop + 2, 12),
            "column": 1,
        },
    ]


def mock_emit_stopped(reason):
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


def mock_evaluate(expression):
    expression = (expression or "").strip()
    if expression == "boom":
        return None
    overrides = MOCK["overrides"]
    x_value = overrides.get("1000:x")
    name_value = overrides.get("1000:name")
    if expression == "x" and x_value is not None:
        return {"result": x_value, "type": "int", "variablesReference": 0}
    if expression == "name" and name_value is not None:
        return {"result": name_value, "type": "str", "variablesReference": 0}
    if expression == "obj.a":
        return {
            "result": overrides.get("1002:a", "1"),
            "type": "int",
            "variablesReference": 0,
        }
    if expression == "obj":
        return {
            "result": "{a: 1, inner: {b: 2}}",
            "type": "dict",
            "variablesReference": 1002,
            "indexedVariables": 0,
            "namedVariables": 2,
        }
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


def handle_mock(req):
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
                "supportsSetVariable": True,
                "supportsCompletionsRequest": True,
                "completionTriggerCharacters": [".", "["],
                "supportsFunctionBreakpoints": True,
                "supportsDataBreakpoints": True,
                "supportsConditionalBreakpoints": True,
                "supportsHitConditionalBreakpoints": True,
                "exceptionBreakpointFilters": [
                    {
                        "filter": "all",
                        "label": "All Exceptions",
                        "default": False,
                    },
                    {
                        "filter": "uncaught",
                        "label": "Uncaught Exceptions",
                        "default": True,
                        "supportsCondition": True,
                        "conditionDescription": "Only break when the condition is true",
                    },
                ],
            },
        )
    elif command in ("launch", "attach"):
        MOCK["program"] = args.get("program", "") or ""
        MOCK["stop_line"] = 2
        MOCK["no_debug"] = bool(args.get("noDebug"))
        MOCK["stop_on_entry"] = bool(args.get("stopOnEntry"))
        MOCK["overrides"] = {}
        MOCK["reverseRun"] = (
            dict(args.get("reverseRunInTerminal"))
            if isinstance(args.get("reverseRunInTerminal"), dict)
            else None
        )
        MOCK["reverseStart"] = (
            dict(args.get("reverseStartDebugging"))
            if isinstance(args.get("reverseStartDebugging"), dict)
            else None
        )
        custom_events = args.get("customEvents")
        MOCK["customEvents"] = (
            [dict(item) for item in custom_events if isinstance(item, dict)]
            if isinstance(custom_events, list)
            else []
        )
        MOCK["nested"] = bool(args.get("nestedVariables"))
        MOCK["paged"] = bool(args.get("pagedVariables"))
        MOCK["mixed"] = bool(args.get("mixedVariables"))
        MOCK["namedPaged"] = bool(args.get("namedPagedVariables"))
        try:
            MOCK["repeat"] = max(0, int(args.get("repeat", 0) or 0))
        except (TypeError, ValueError):
            MOCK["repeat"] = 0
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
        respond(req, {})
        if MOCK.get("reverseRun"):
            reverse_run = dict(MOCK["reverseRun"])
            if not reverse_run.get("cwd"):
                program = MOCK.get("program") or ""
                reverse_run["cwd"] = (
                    os.path.dirname(program) if program else os.getcwd()
                )
            send_reverse_request("runInTerminal", reverse_run)
        if MOCK.get("reverseStart"):
            send_reverse_request("startDebugging", dict(MOCK["reverseStart"]))
        event("initialized", {})
    elif command == "setBreakpoints":
        source = args.get("source") or {}
        breakpoints = args.get("breakpoints") or []
        lines = [int(bp.get("line")) for bp in breakpoints if bp.get("line") is not None]
        log(
            "setBreakpoints",
            {
                "path": source.get("path"),
                "lines": lines,
                "breakpoints": breakpoints,
            },
        )
        MOCK["breakpoints"] = lines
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
        event("output", {"category": "console", "output": f"Set breakpoints: lines={lines}\n"})
    elif command == "setExceptionBreakpoints":
        filters = args.get("filters") or []
        log("setExceptionBreakpoints", {"filters": filters})
        MOCK["exceptionFilters"] = filters
        respond(
            req,
            {
                "breakpoints": [
                    {"id": i + 1, "verified": True} for i, _ in enumerate(filters)
                ]
            },
        )
    elif command == "setFunctionBreakpoints":
        breakpoints = args.get("breakpoints") or []
        log("setFunctionBreakpoints", {"breakpoints": breakpoints})
        MOCK["functionBreakpoints"] = breakpoints
        result = []
        for i, bp in enumerate(breakpoints):
            name = str(bp.get("name", ""))
            verified = name != "missing"
            item = {"id": 100 + i, "verified": verified}
            if not verified:
                item["message"] = f"Function '{name}' not found"
            result.append(item)
        respond(req, {"breakpoints": result})
    elif command == "setDataBreakpoints":
        breakpoints = args.get("breakpoints") or []
        log("setDataBreakpoints", {"breakpoints": breakpoints})
        MOCK["dataBreakpoints"] = breakpoints
        result = []
        for i, bp in enumerate(breakpoints):
            data_id = str(bp.get("dataId", ""))
            verified = data_id != "invalid"
            item = {"id": 200 + i, "verified": verified}
            if not verified:
                item["message"] = f"Data id '{data_id}' is not available"
            result.append(item)
        respond(req, {"breakpoints": result})
    elif command == "dataBreakpointInfo":
        name = str(args.get("name", ""))
        log(
            "dataBreakpointInfo",
            {
                "name": name,
                "variablesReference": args.get("variablesReference"),
            },
        )
        if name == "invalid":
            respond(
                req,
                {
                    "dataId": None,
                    "description": "Not available",
                    "accessTypes": [],
                    "canPersist": False,
                },
            )
        else:
            respond(
                req,
                {
                    "dataId": f"data:{name}",
                    "description": f"Change of {name}",
                    "accessTypes": ["read", "write"],
                    "canPersist": True,
                },
            )
    elif command == "configurationDone":
        log("configurationDone")
        respond(req, {})
        if MOCK["no_debug"]:
            event("output", {"category": "stdout", "output": "Running without debugging\n"})
            event("exited", {"exitCode": 0})
            event("terminated", {})
            return True
        event("output", {"category": "stdout", "output": "hello from mock\n"})
        for custom_event in MOCK.get("customEvents", []):
            name = str(custom_event.get("event", ""))
            if name:
                log("customEvent", {"event": name, "body": custom_event.get("body")})
                event(name, custom_event.get("body"))
        bps = sorted(MOCK["breakpoints"])
        if MOCK["legacy"] or MOCK["stop_on_entry"] or not bps:
            MOCK["stop_line"] = 2
            mock_emit_stopped("entry")
        else:
            MOCK["stop_line"] = bps[0]
            mock_emit_stopped("breakpoint")
    elif command == "threads":
        log("threads")
        respond(req, {"threads": [{"id": 1, "name": "Main Thread"}]})
    elif command == "stackTrace":
        log("stackTrace", {"threadId": args.get("threadId")})
        frames = mock_frames()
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
        log(
            "variables",
            {
                "variablesReference": ref,
                "filter": args.get("filter"),
                "start": args.get("start"),
                "count": args.get("count"),
            },
        )
        overrides = MOCK["overrides"]
        if ref == 1000:
            variables = [
                {
                    "name": "x",
                    "value": overrides.get("1000:x", "42"),
                    "type": "int",
                    "variablesReference": 0,
                    "evaluateName": "x",
                },
                {
                    "name": "name",
                    "value": overrides.get("1000:name", '"mock"'),
                    "type": "str",
                    "variablesReference": 0,
                    "evaluateName": "name",
                },
            ]
            if MOCK["nested"]:
                variables.append(
                    {
                        "name": "obj",
                        "value": "{a: 1, inner: {b: 2}}",
                        "type": "dict",
                        "variablesReference": 1002,
                        "evaluateName": "obj",
                    }
                )
            if MOCK["paged"]:
                variables.append(
                    {
                        "name": "items",
                        "value": "[235 items]",
                        "type": "list",
                        "variablesReference": 1200,
                        "indexedVariables": 235,
                        "namedVariables": 0,
                    }
                )
            if MOCK["mixed"]:
                variables.append(
                    {
                        "name": "mixed",
                        "value": "{alpha, beta, ...}",
                        "type": "dict/list",
                        "variablesReference": 1202,
                        "indexedVariables": 135,
                        "namedVariables": 2,
                    }
                )
            if MOCK["namedPaged"]:
                variables.append(
                    {
                        "name": "named",
                        "value": "[130 named]",
                        "type": "dict",
                        "variablesReference": 1203,
                        "indexedVariables": 0,
                        "namedVariables": 130,
                    }
                )
        elif ref == 1200:
            total = 235
            start = int(args.get("start", 0) or 0)
            count_arg = args.get("count")
            count = total - start if count_arg is None else max(0, int(count_arg))
            end = min(total, start + count)
            variables = [
                {
                    "name": f"[{index}]",
                    "value": str(index),
                    "type": "int",
                    "variablesReference": 0,
                }
                for index in range(start, end)
            ]
        elif ref == 1202:
            filt = args.get("filter")
            start = int(args.get("start", 0) or 0)
            count_arg = args.get("count")
            if filt == "named":
                named = [
                    {"name": "alpha", "value": "'A'", "type": "str", "variablesReference": 0},
                    {"name": "beta", "value": "'B'", "type": "str", "variablesReference": 0},
                ]
                count = len(named) if count_arg is None else max(0, int(count_arg))
                variables = named[start : start + count]
            else:
                total = 135
                count = total - start if count_arg is None else max(0, int(count_arg))
                end = min(total, start + count)
                variables = [
                    {
                        "name": f"[{index}]",
                        "value": str(index),
                        "type": "int",
                        "variablesReference": 0,
                    }
                    for index in range(start, end)
                ]
        elif ref == 1203:
            total = 130
            start = int(args.get("start", 0) or 0)
            count_arg = args.get("count")
            count = total - start if count_arg is None else max(0, int(count_arg))
            end = min(total, start + count)
            variables = [
                {
                    "name": f"key_{index}",
                    "value": f"v{index}",
                    "type": "str",
                    "variablesReference": 0,
                }
                for index in range(start, end)
            ]
        elif ref == 1001:
            variables = [
                {
                    "name": "GLOBAL",
                    "value": "true",
                    "type": "bool",
                    "variablesReference": 0,
                }
            ]
        elif ref == 1002:
            variables = [
                {
                    "name": "a",
                    "value": overrides.get("1002:a", "1"),
                    "type": "int",
                    "variablesReference": 0,
                    "evaluateName": "obj.a",
                },
                {
                    "name": "inner",
                    "value": "{b: 2}",
                    "type": "dict",
                    "variablesReference": 1003,
                    "evaluateName": "obj.inner",
                },
            ]
        elif ref == 1003:
            variables = [
                {
                    "name": "b",
                    "value": overrides.get("1003:b", "2"),
                    "type": "int",
                    "variablesReference": 0,
                    "evaluateName": "obj.inner.b",
                }
            ]
        else:
            variables = []
        respond(req, {"variables": variables})
    elif command == "setVariable":
        ref = args.get("variablesReference")
        name = str(args.get("name", ""))
        value = str(args.get("value", ""))
        log(
            "setVariable",
            {"variablesReference": ref, "name": name, "value": value},
        )
        MOCK["overrides"][f"{ref}:{name}"] = value
        respond(req, {"value": value, "type": "int", "variablesReference": 0})
    elif command == "evaluate":
        expression = args.get("expression", "")
        log(
            "evaluate",
            {
                "expression": expression,
                "frameId": args.get("frameId"),
                "context": args.get("context"),
            },
        )
        result = mock_evaluate(expression)
        if result is None:
            respond(req, None, success=False, message="NameError: boom")
        else:
            respond(req, result)
    elif command == "completions":
        text = str(args.get("text") or "")
        column = args.get("column")
        try:
            column = int(column)
        except (TypeError, ValueError):
            column = len(text) + 1
        log(
            "completions",
            {"text": text, "column": column, "frameId": args.get("frameId")},
        )
        # `column` is 1-based; completion `start` offsets are 0-based character
        # offsets into the request text (matching VS Code's debug console).
        cursor = max(0, min(len(text), column - 1))
        prefix = text[:cursor]
        match = re.search(r"([A-Za-z_][A-Za-z0-9_]*)$", prefix)
        qualifier = match.group(1) if match else ""
        start = cursor - len(qualifier)
        before = prefix[:start]
        targets = []
        if before.endswith("obj.inner."):
            fields = [("b", "field", "int")]
        elif before.endswith("obj."):
            fields = [("a", "field", "int"), ("inner", "field", "dict")]
        else:
            fields = None
        if fields is not None:
            for label, kind, detail in fields:
                if label.lower().startswith(qualifier.lower()):
                    targets.append(
                        {
                            "label": label,
                            "type": kind,
                            "detail": detail,
                            "start": start,
                            "length": len(qualifier),
                        }
                    )
        else:
            candidates = [
                ("x", "x", "variable", "int"),
                ("x * 2", "x * 2", "text", "int"),
                ("name", "name", "variable", "str"),
                ("obj", "obj", "variable", "dict"),
                ("echo:", "echo:", "text", "str"),
            ]
            for label, insert_text, kind, detail in candidates:
                if label.lower().startswith(qualifier.lower()):
                    item = {
                        "label": label,
                        "type": kind,
                        "detail": detail,
                        "start": start,
                        "length": len(qualifier),
                    }
                    if insert_text != label:
                        item["text"] = insert_text
                    targets.append(item)
        respond(req, {"targets": targets})
    elif command == "continue":
        log("continue", {"threadId": args.get("threadId")})
        respond(req, {"allThreadsContinued": True})
        event("continued", {"threadId": 1, "allThreadsContinued": True})
        bps = sorted(MOCK["breakpoints"])
        next_bp = next((line for line in bps if line > MOCK["stop_line"]), None)
        if next_bp is not None:
            MOCK["stop_line"] = next_bp
            mock_emit_stopped("breakpoint")
        elif MOCK["repeat"] > 0 and bps:
            MOCK["repeat"] -= 1
            MOCK["stop_line"] = bps[0]
            mock_emit_stopped("breakpoint")
        else:
            event("output", {"category": "stdout", "output": "Program finished\n"})
            event("exited", {"exitCode": 0})
            event("terminated", {})
    elif command in ("next", "stepIn", "stepOut"):
        log(command, {"threadId": args.get("threadId")})
        respond(req, {})
        if command == "stepOut":
            MOCK["stop_line"] = max(1, MOCK["stop_line"] - 1)
        else:
            MOCK["stop_line"] = min(12, MOCK["stop_line"] + 1)
        mock_emit_stopped("step")
    elif command == "pause":
        log("pause", {"threadId": args.get("threadId")})
        respond(req, {})
        mock_emit_stopped("pause")
    elif command in ("disconnect", "terminate"):
        log(
            command,
            {
                "restart": args.get("restart"),
                "terminateDebuggee": args.get("terminateDebuggee"),
            },
        )
        respond(req, {})
        event("terminated", {})
        event("exited", {"exitCode": 0})
        time.sleep(0.02)
        return True
    else:
        log("unsupported", {"command": command})
        respond(req, None, success=False, message=f"unsupported request: {command}")
    return False


# ---------------------------------------------------------------------------
# type: "bucode-mock" — VS Code parity test adapter
# ---------------------------------------------------------------------------


def remote_source_obj():
    path = program_path or "mock_program.py"
    return {"name": os.path.basename(path), "path": path}


def remote_local_variables():
    return [
        {"name": "message", "value": "'hello'", "type": "str", "variablesReference": 0},
        {
            "name": "total",
            "value": str(current_line - 1),
            "type": "int",
            "variablesReference": 0,
        },
        {
            "name": "idx",
            "value": str(max(0, current_line - 3)),
            "type": "int",
            "variablesReference": 0,
        },
    ]


def handle_remote(req):
    global launch_args, breakpoint_lines, current_line, program_path
    command = req.get("command", "")
    args = req.get("arguments") or {}
    if command == "initialize":
        respond(
            req,
            body={
                "supportsConfigurationDoneRequest": True,
                "supportsEvaluateForHovers": True,
                "supportsSetVariable": False,
                "supportsTerminateRequest": True,
            },
        )
    elif command == "launch" or command == "attach":
        launch_args = args
        program_path = (
            os.path.realpath(args.get("program", "")) if args.get("program") else ""
        )
        respond(req)
        event("output", {"category": "console", "output": "Mock debug adapter launched\n"})
        event("initialized", {})
    elif command == "setBreakpoints":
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
    elif command == "setExceptionBreakpoints":
        respond(req, body={"breakpoints": []})
    elif command == "configurationDone":
        respond(req)
        if launch_args.get("noDebug"):
            event("output", {"category": "stdout", "output": "Running without debugging\n"})
            event("exited", {"exitCode": 0})
            event("terminated", {})
            return True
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
    elif command == "threads":
        respond(req, body={"threads": [{"id": 1, "name": "MainThread"}]})
    elif command == "stackTrace":
        respond(
            req,
            body={
                "stackFrames": [
                    {
                        "id": 1,
                        "name": "mock_main",
                        "source": remote_source_obj(),
                        "line": current_line,
                        "column": 1,
                    },
                    {
                        "id": 2,
                        "name": "<module>",
                        "source": remote_source_obj(),
                        "line": 1,
                        "column": 1,
                    },
                ],
                "totalFrames": 2,
            },
        )
    elif command == "scopes":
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
    elif command == "variables":
        ref = args.get("variablesReference", 0)
        if ref == 1000:
            variables = remote_local_variables()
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
    elif command in ("next", "stepIn", "stepOut"):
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
    elif command == "continue":
        respond(req, body={"allThreadsContinued": True})
        event("continued", {"threadId": 1, "allThreadsContinued": True})
        event("output", {"category": "stdout", "output": "Program finished\n"})
        event("exited", {"exitCode": 0})
        event("terminated", {})
        return True
    elif command == "pause":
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
    elif command == "evaluate":
        expr = str(args.get("expression", "")).strip()
        if expr.replace(" ", "") == "1+1":
            result = "2"
        elif expr == "message":
            result = "'hello'"
        else:
            result = f"<{expr}>"
        respond(req, body={"result": result, "variablesReference": 0})
    elif command == "disconnect":
        respond(req)
        return True
    elif command == "terminate":
        respond(req)
        event("exited", {"exitCode": 0})
        event("terminated", {})
        return True
    else:
        respond(req)
    return False


def run_session():
    global MODE
    while True:
        req = read_message()
        if req is None:
            break
        if req.get("type") == "response":
            log(
                "reverseResponse",
                {
                    "command": req.get("command"),
                    "request_seq": req.get("request_seq"),
                    "success": req.get("success"),
                    "message": req.get("message"),
                    "body": req.get("body"),
                },
            )
            continue
        if req.get("type") != "request":
            continue
        command = req.get("command", "")
        args = req.get("arguments") or {}
        if MODE is None and command in ("launch", "attach"):
            MODE = "mock" if args.get("type") == "mock" else "bucode-mock"
        try:
            if MODE == "mock":
                done = handle_mock(req)
            elif MODE == "bucode-mock":
                done = handle_remote(req)
            else:
                # Requests before launch (normally initialize).
                log("initialize", {"adapterID": args.get("adapterID")})
                capabilities = {
                    "supportsConfigurationDoneRequest": True,
                    "supportsEvaluateForHovers": True,
                    "supportsSetVariable": False,
                    "supportsTerminateRequest": True,
                }
                if args.get("adapterID") == "mock":
                    capabilities["supportsCompletionsRequest"] = True
                    capabilities["completionTriggerCharacters"] = [".", "["]
                    capabilities["supportsFunctionBreakpoints"] = True
                    capabilities["supportsDataBreakpoints"] = True
                    capabilities["supportsConditionalBreakpoints"] = True
                    capabilities["supportsHitConditionalBreakpoints"] = True
                    capabilities["exceptionBreakpointFilters"] = [
                        {
                            "filter": "all",
                            "label": "All Exceptions",
                            "default": False,
                        },
                        {
                            "filter": "uncaught",
                            "label": "Uncaught Exceptions",
                            "default": True,
                            "supportsCondition": True,
                            "conditionDescription": "Only break when the condition is true",
                        },
                    ]
                respond(req, capabilities)
                done = False
        except Exception as error:  # pragma: no cover - diagnostic aid
            log("adapter-error", {"error": repr(error)})
            respond(req, None, success=False, message=str(error))
            done = False
        if done:
            break
    log("exit")


def main():
    global STDIN, STDOUT, MODE
    tcp_port = None
    if "--tcp" in sys.argv:
        index = sys.argv.index("--tcp")
        tcp_port = int(sys.argv[index + 1]) if index + 1 < len(sys.argv) else 0
    MODE = None
    log(
        "started",
        {
            "pid": os.getpid(),
            "env": os.environ.get("MOCK_DAP_MODE", ""),
            "descEnv": os.environ.get("DESC_ENV", ""),
        },
    )
    if tcp_port is not None:
        server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        server.bind(("127.0.0.1", tcp_port))
        server.listen(1)
        actual_port = server.getsockname()[1]
        print(f"PORT {actual_port}", flush=True)
        conn, _addr = server.accept()
        try:
            STDIN = conn.makefile("rb")
            STDOUT = conn.makefile("wb")
            run_session()
        finally:
            try:
                STDIN.close()
            except Exception:
                pass
            try:
                STDOUT.close()
            except Exception:
                pass
            conn.close()
            server.close()
    else:
        run_session()


if __name__ == "__main__":
    main()
