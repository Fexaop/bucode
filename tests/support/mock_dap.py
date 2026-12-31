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
MAX_MESSAGE_BYTES = 64 * 1024 * 1024
MAX_DAP_LINE = 0xFFFFFFFF


class TransportClosed(Exception):
    """Raised when the DAP client closes its end of the transport."""


# Shared breakpoint bookkeeping. Breakpoints are keyed by canonical source path.
# DAP lines are 1-based; a line <= 0 is the documented mock convention for an
# unverified breakpoint (returned with ``verified: false`` and a message).
NEXT_BREAKPOINT_ID = 1


def next_breakpoint_id():
    global NEXT_BREAKPOINT_ID
    value = NEXT_BREAKPOINT_ID
    NEXT_BREAKPOINT_ID += 1
    return value


def requested_breakpoint_line(line):
    if isinstance(line, bool) or line is None:
        return None
    if isinstance(line, int):
        return line
    if isinstance(line, float):
        return int(line) if line.is_integer() else None
    if isinstance(line, str):
        try:
            return int(line.strip(), 10)
        except ValueError:
            return None
    return None


def source_key(source):
    path = (source or {}).get("path") or ""
    return os.path.realpath(path) if path else ""


def breakpoint_entry(line, raw_line):
    number = requested_breakpoint_line(line)
    verified = number is not None and 0 < number <= MAX_DAP_LINE
    entry = {"line": number, "id": next_breakpoint_id(), "verified": verified}
    if not verified:
        entry["message"] = f"Invalid line {raw_line!r}"
    return entry


def breakpoint_response_line(entry):
    number = entry["line"]
    if number is None or number < 0 or number > MAX_DAP_LINE:
        return 0
    return number


# Shared / bucode-mock state
launch_args = {}
remote_breakpoints = {}  # source path -> list of breakpoint dicts
remote_stop_path = None
current_line = 3
program_path = ""

# "mock" adapter state
MOCK = {
    "program": "",
    "breakpoints": {},  # source path -> list of breakpoint dicts
    "stop_path": None,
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
    "loadedSources": [],
    "loadedSourceEvents": [],
    "capabilityUpdate": None,
    "exceptionInfo": None,
    "stopOnException": False,
    "supportsSetExpression": True,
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
    try:
        headers = {}
        while True:
            line = STDIN.readline()
            if not line:
                return None
            text = line.decode("utf-8", "replace").strip()
            if not text:
                break
            key, separator, value = text.partition(":")
            if not separator:
                continue
            headers[key.strip().lower()] = value.strip()
        raw_length = headers.get("content-length")
        try:
            length = int(raw_length, 10) if raw_length is not None else 0
        except ValueError:
            log("framing-error", {"error": f"invalid Content-Length {raw_length!r}"})
            return None
        if length <= 0 or length > MAX_MESSAGE_BYTES:
            log("framing-error", {"error": f"invalid Content-Length {raw_length!r}"})
            return None
        chunks = []
        remaining = length
        while remaining > 0:
            chunk = STDIN.read(remaining)
            if not chunk:
                log("framing-error", {"error": "unexpected EOF in message body"})
                return None
            chunks.append(chunk)
            remaining -= len(chunk)
        data = b"".join(chunks) if len(chunks) > 1 else chunks[0]
        try:
            message = json.loads(data.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            log("framing-error", {"error": repr(error)})
            return None
        if not isinstance(message, dict):
            log(
                "framing-error",
                {"error": f"message is not an object: {type(message).__name__}"},
            )
            return None
        return message
    except OSError as error:
        log("transport-error", {"error": repr(error)})
        return None


def send(obj):
    global SEQ
    SEQ += 1
    obj = dict(obj)
    obj["seq"] = SEQ
    data = json.dumps(obj, separators=(",", ":")).encode("utf-8")
    payload = f"Content-Length: {len(data)}\r\n\r\n".encode("ascii") + data
    try:
        # Write unbuffered so a closed peer cannot leave dirty data for Python
        # to flush (and fail on) during interpreter shutdown.
        fd = STDOUT.fileno()
        view = memoryview(payload)
        while view:
            written = os.write(fd, view)
            if written <= 0:
                raise TransportClosed("short write")
            view = view[written:]
    except OSError as error:
        raise TransportClosed(str(error)) from error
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
    path = MOCK.get("stop_path") or MOCK["program"] or "mock_program.py"
    return {"name": os.path.basename(path), "path": path}


def mock_all_breakpoints():
    entries = []
    for path, breakpoints in MOCK["breakpoints"].items():
        for bp in breakpoints:
            if bp.get("verified"):
                entries.append((path, bp))
    return entries


def mock_sorted_breakpoints():
    entries = mock_all_breakpoints()
    program = os.path.realpath(MOCK["program"]) if MOCK.get("program") else ""
    if program:
        own = [entry for entry in entries if entry[0] == program]
        if own:
            entries = own
    return sorted(entries, key=lambda entry: (entry[1]["line"], entry[1]["id"], entry[0]))


def mock_session_breakpoints():
    stop_path = MOCK.get("stop_path")
    if stop_path:
        own = [
            (stop_path, bp)
            for bp in MOCK["breakpoints"].get(stop_path, [])
            if bp.get("verified")
        ]
        if own:
            return sorted(own, key=lambda entry: (entry[1]["line"], entry[1]["id"]))
    return mock_sorted_breakpoints()


def mock_hit_ids():
    stop_line = MOCK["stop_line"]
    return sorted(
        {
            bp["id"]
            for _path, bp in mock_session_breakpoints()
            if bp["line"] == stop_line
        }
    )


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
    body = {
        "reason": reason,
        "description": f"Paused on {reason}",
        "threadId": 1,
        "allThreadsStopped": True,
    }
    if reason == "breakpoint":
        hit_ids = mock_hit_ids()
        if hit_ids:
            body["hitBreakpointIds"] = hit_ids
    event("stopped", body)


def mock_override(key, expr, default):
    overrides = MOCK["overrides"]
    if key is not None and key in overrides:
        return overrides[key]
    if expr is not None and f"expr:{expr}" in overrides:
        return overrides[f"expr:{expr}"]
    return default


def mock_evaluate(expression):
    expression = (expression or "").strip()
    if expression == "boom":
        return None
    x_value = mock_override("1000:x", "x", None)
    name_value = mock_override("1000:name", "name", None)
    if expression == "x" and x_value is not None:
        return {"result": x_value, "type": "int", "variablesReference": 0}
    if expression == "name" and name_value is not None:
        return {"result": name_value, "type": "str", "variablesReference": 0}
    if expression == "obj.a":
        return {
            "result": mock_override("1002:a", "obj.a", "1"),
            "type": "int",
            "variablesReference": 0,
        }
    if expression == "obj":
        return {
            "result": mock_override("1000:obj", "obj", "{a: 1, inner: {b: 2}}"),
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


def mock_capabilities():
    return {
        "supportsConfigurationDoneRequest": True,
        "supportsEvaluateForHovers": True,
        "supportsTerminateRequest": True,
        "supportsSetVariable": True,
        "supportsSetExpression": MOCK.get("supportsSetExpression", True),
        "supportsCompletionsRequest": True,
        "completionTriggerCharacters": [".", "["],
        "supportsFunctionBreakpoints": True,
        "supportsDataBreakpoints": True,
        "supportsConditionalBreakpoints": True,
        "supportsHitConditionalBreakpoints": True,
        "supportsExceptionInfoRequest": True,
        "supportsLoadedSourcesRequest": True,
        "supportsStepBack": True,
        "supportsSteppingGranularity": True,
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
    }


def remote_capabilities():
    return {
        "supportsConfigurationDoneRequest": True,
        "supportsEvaluateForHovers": True,
        "supportsSetVariable": False,
        "supportsTerminateRequest": True,
    }


def handle_mock(req):
    command = req.get("command", "")
    args = req.get("arguments") or {}
    if command == "initialize":
        log("initialize", {"adapterID": args.get("adapterID")})
        respond(req, mock_capabilities())
    elif command in ("launch", "attach"):
        MOCK["program"] = args.get("program", "") or ""
        MOCK["stop_path"] = None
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
        loaded_sources = args.get("loadedSources")
        MOCK["loadedSources"] = (
            [dict(item) for item in loaded_sources if isinstance(item, dict)]
            if isinstance(loaded_sources, list)
            else []
        )
        loaded_source_events = args.get("loadedSourceEvents")
        MOCK["loadedSourceEvents"] = (
            [dict(item) for item in loaded_source_events if isinstance(item, dict)]
            if isinstance(loaded_source_events, list)
            else []
        )
        capability_update = args.get("capabilityUpdate")
        MOCK["capabilityUpdate"] = (
            dict(capability_update) if isinstance(capability_update, dict) else None
        )
        exception_info = args.get("exceptionInfo")
        MOCK["exceptionInfo"] = (
            dict(exception_info) if isinstance(exception_info, dict) else None
        )
        MOCK["stopOnException"] = bool(args.get("stopOnException"))
        supports_set_expression = args.get("supportsSetExpression")
        MOCK["supportsSetExpression"] = (
            True if supports_set_expression is None else bool(supports_set_expression)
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
        path = source_key(source)
        breakpoints = args.get("breakpoints") or []
        lines = []
        stored = []
        response = []
        for bp in breakpoints:
            raw_line = bp.get("line")
            entry = breakpoint_entry(raw_line, raw_line)
            if entry["line"] is not None:
                lines.append(entry["line"])
            stored.append(entry)
            item = {
                "id": entry["id"],
                "verified": entry["verified"],
                "line": breakpoint_response_line(entry),
                "source": {"path": source.get("path")},
            }
            if not entry["verified"]:
                item["message"] = entry["message"]
            response.append(item)
        log(
            "setBreakpoints",
            {
                "path": source.get("path"),
                "lines": lines,
                "breakpoints": breakpoints,
            },
        )
        # Empty requests clear this source's breakpoints.
        MOCK["breakpoints"][path] = stored
        respond(req, {"breakpoints": response})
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
        if MOCK.get("capabilityUpdate"):
            log("capabilitiesEvent", {"capabilities": MOCK["capabilityUpdate"]})
            event("capabilities", {"capabilities": MOCK["capabilityUpdate"]})
        bps = mock_sorted_breakpoints()
        if MOCK.get("stopOnException"):
            MOCK["stop_path"] = None
            MOCK["stop_line"] = 2
            mock_emit_stopped("exception")
        elif MOCK["legacy"] or MOCK["stop_on_entry"] or not bps:
            MOCK["stop_path"] = None
            MOCK["stop_line"] = 2
            mock_emit_stopped("entry")
        else:
            stop_path, bp = bps[0]
            MOCK["stop_path"] = stop_path
            MOCK["stop_line"] = bp["line"]
            mock_emit_stopped("breakpoint")
    elif command == "loadedSources":
        log("loadedSources")
        sources = MOCK.get("loadedSources") or [mock_source_obj()]
        respond(req, {"sources": sources})
        for loaded_event in MOCK.get("loadedSourceEvents", []):
            reason = loaded_event.get("reason")
            source = loaded_event.get("source")
            if reason and isinstance(source, dict):
                log("loadedSourceEvent", {"reason": reason, "source": source})
                event("loadedSource", {"reason": reason, "source": source})
    elif command == "exceptionInfo":
        log("exceptionInfo", {"threadId": args.get("threadId")})
        info = MOCK.get("exceptionInfo") or {
            "exceptionId": "MockError",
            "description": "Mock exception",
            "breakMode": "always",
            "details": {
                "typeName": "MockError",
                "fullTypeName": "mock.MockError",
                "message": "something went wrong",
                "stackTrace": "  at main (mock_program.py:2)\n  at helper (mock_program.py:4)",
                "evaluateName": "exc",
                "innerException": [
                    {
                        "typeName": "RootError",
                        "message": "root cause",
                    }
                ],
            },
        }
        respond(req, info)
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
                    "value": mock_override("1000:x", "x", "42"),
                    "type": "int",
                    "variablesReference": 0,
                    "evaluateName": "x",
                },
                {
                    "name": "name",
                    "value": mock_override("1000:name", "name", '"mock"'),
                    "type": "str",
                    "variablesReference": 0,
                    "evaluateName": "name",
                },
            ]
            if MOCK["nested"]:
                variables.append(
                    {
                        "name": "obj",
                        "value": mock_override("1000:obj", "obj", "{a: 1, inner: {b: 2}}"),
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
                    "value": mock_override("1001:GLOBAL", None, "true"),
                    "type": "bool",
                    "variablesReference": 0,
                }
            ]
        elif ref == 1002:
            variables = [
                {
                    "name": "a",
                    "value": mock_override("1002:a", "obj.a", "1"),
                    "type": "int",
                    "variablesReference": 0,
                    "evaluateName": "obj.a",
                },
                {
                    "name": "inner",
                    "value": mock_override("1002:inner", "obj.inner", "{b: 2}"),
                    "type": "dict",
                    "variablesReference": 1003,
                    "evaluateName": "obj.inner",
                },
            ]
        elif ref == 1003:
            variables = [
                {
                    "name": "b",
                    "value": mock_override("1003:b", "obj.inner.b", "2"),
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
    elif command == "setExpression":
        expression = str(args.get("expression", ""))
        value = str(args.get("value", ""))
        log(
            "setExpression",
            {
                "expression": expression,
                "frameId": args.get("frameId"),
                "value": value,
            },
        )
        MOCK["overrides"][f"expr:{expression}"] = value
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
        bps = mock_session_breakpoints()
        next_entry = next(
            (entry for entry in bps if entry[1]["line"] > MOCK["stop_line"]), None
        )
        if next_entry is not None:
            stop_path, bp = next_entry
            MOCK["stop_path"] = stop_path
            MOCK["stop_line"] = bp["line"]
            mock_emit_stopped("breakpoint")
        elif MOCK["repeat"] > 0 and bps:
            MOCK["repeat"] -= 1
            stop_path, bp = bps[0]
            MOCK["stop_path"] = stop_path
            MOCK["stop_line"] = bp["line"]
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
        event("exited", {"exitCode": 0})
        event("terminated", {})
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
    path = remote_stop_path or program_path or "mock_program.py"
    return {"name": os.path.basename(path), "path": path}


def remote_session_breakpoints():
    if program_path:
        own = [
            (program_path, bp)
            for bp in remote_breakpoints.get(program_path, [])
            if bp.get("verified")
        ]
        if own:
            return sorted(own, key=lambda entry: (entry[1]["line"], entry[1]["id"]))
    entries = [
        (path, bp)
        for path, breakpoints in remote_breakpoints.items()
        for bp in breakpoints
        if bp.get("verified")
    ]
    return sorted(entries, key=lambda entry: (entry[1]["line"], entry[1]["id"], entry[0]))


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
    global launch_args, remote_stop_path, current_line, program_path
    command = req.get("command", "")
    args = req.get("arguments") or {}
    if command == "initialize":
        respond(req, body=remote_capabilities())
    elif command == "launch" or command == "attach":
        launch_args = args
        program_path = (
            os.path.realpath(args.get("program", "")) if args.get("program") else ""
        )
        remote_stop_path = None
        respond(req)
        event("output", {"category": "console", "output": "Mock debug adapter launched\n"})
        event("initialized", {})
    elif command == "setBreakpoints":
        source = args.get("source") or {}
        path = source_key(source)
        breakpoints = args.get("breakpoints") or []
        lines = []
        stored = []
        response = []
        for bp in breakpoints:
            raw_line = bp.get("line")
            entry = breakpoint_entry(raw_line, raw_line)
            if entry["line"] is not None:
                lines.append(entry["line"])
            stored.append(entry)
            item = {
                "id": entry["id"],
                "verified": entry["verified"],
                "line": breakpoint_response_line(entry),
                "source": source,
            }
            if not entry["verified"]:
                item["message"] = entry["message"]
            response.append(item)
        # An empty request replaces (clears) this source's breakpoints.
        remote_breakpoints[path] = stored
        if not program_path and source.get("path"):
            program_path = os.path.realpath(source["path"])
        respond(req, body={"breakpoints": response})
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
        bps = remote_session_breakpoints()
        hit_ids = []
        if bps:
            save_path, selected = bps[0]
            remote_stop_path = save_path
            current_line = selected["line"]
            reason = "breakpoint"
            hit_ids = sorted(
                {
                    bp["id"]
                    for path, bp in bps
                    if path == save_path and bp["line"] == current_line
                }
            )
        else:
            remote_stop_path = None
            current_line = 2
            reason = "entry"
        event(
            "output",
            {
                "category": "console",
                "output": f"Paused at mock line {current_line} ({reason})\n",
            },
        )
        stopped_body = {
            "reason": reason,
            "threadId": 1,
            "allThreadsStopped": True,
            "description": "Paused on breakpoint"
            if reason == "breakpoint"
            else "Paused on entry",
        }
        if hit_ids:
            stopped_body["hitBreakpointIds"] = hit_ids
        event("stopped", stopped_body)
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
                if command == "initialize":
                    log("initialize", {"adapterID": args.get("adapterID")})
                    capabilities = (
                        mock_capabilities()
                        if args.get("adapterID") == "mock"
                        else remote_capabilities()
                    )
                    respond(req, capabilities)
                else:
                    log("unsupported", {"command": command})
                    respond(
                        req,
                        None,
                        success=False,
                        message=f"unsupported request: {command}",
                    )
                done = False
        except TransportClosed:
            break
        except Exception as error:  # pragma: no cover - diagnostic aid
            log("adapter-error", {"error": repr(error)})
            try:
                respond(req, None, success=False, message=str(error))
            except TransportClosed:
                break
            done = False
        if done:
            break
    log("exit")


def main():
    global STDIN, STDOUT, MODE
    tcp_port = None
    if "--tcp" in sys.argv:
        index = sys.argv.index("--tcp")
        if index + 1 >= len(sys.argv):
            print("--tcp requires a port", file=sys.stderr)
            return 1
        try:
            tcp_port = int(sys.argv[index + 1], 10)
        except ValueError:
            print(f"invalid --tcp port: {sys.argv[index + 1]!r}", file=sys.stderr)
            return 1
        if not 0 <= tcp_port <= 65535:
            print(f"invalid --tcp port: {tcp_port}", file=sys.stderr)
            return 1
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
        try:
            server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            server.bind(("127.0.0.1", tcp_port))
            server.listen(1)
            print(f"PORT {server.getsockname()[1]}", flush=True)
            conn, _addr = server.accept()
        finally:
            server.close()
        stdin_stream = stdout_stream = None
        try:
            stdin_stream = conn.makefile("rb")
            stdout_stream = conn.makefile("wb")
            STDIN = stdin_stream
            STDOUT = stdout_stream
            run_session()
        finally:
            for stream in (stdin_stream, stdout_stream):
                if stream is not None:
                    try:
                        stream.close()
                    except Exception:
                        pass
            try:
                conn.close()
            except Exception:
                pass
    else:
        run_session()
    return 0


if __name__ == "__main__":
    sys.exit(main())
