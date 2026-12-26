#!/usr/bin/env python3
"""Minimal Debug Adapter Protocol server used by unit and workbench tests.

Talks Content-Length framed JSON over stdin/stdout. Implements the handshake
(initialize -> launch/attach -> initialized -> setBreakpoints ->
configurationDone), stops on the first configured breakpoint (or entry),
serves threads/stackTrace/scopes/variables/evaluate, and supports stepping and
continue (which prints output and terminates).
"""

import json
import os
import sys


class Server:
    def __init__(self):
        self.seq = 1
        self.breakpoints = {}  # path -> [lines]
        self.raw_breakpoints = {}  # path -> [breakpoint dicts as received]
        self.program = None
        self.stop_line = 1
        self.stop_path = None
        self.initialized_sent = False
        self.stopped = False

    # ---- framing ---------------------------------------------------------

    def send(self, msg):
        msg["seq"] = self.seq
        self.seq += 1
        body = json.dumps(msg).encode("utf-8")
        sys.stdout.buffer.write(
            ("Content-Length: %d\r\n\r\n" % len(body)).encode("ascii") + body
        )
        sys.stdout.buffer.flush()

    def respond(self, request, body=None, success=True, message=None):
        msg = {
            "type": "response",
            "request_seq": request["seq"],
            "command": request.get("command", ""),
            "success": success,
        }
        if body is not None:
            msg["body"] = body
        if message:
            msg["message"] = message
        self.send(msg)

    def event(self, name, body=None):
        msg = {"type": "event", "event": name}
        if body is not None:
            msg["body"] = body
        self.send(msg)

    def read(self):
        headers = {}
        while True:
            line = sys.stdin.buffer.readline()
            if not line:
                return None
            line = line.decode("ascii", "replace").strip()
            if not line:
                break
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        length = int(headers.get("content-length", "0"))
        if length <= 0:
            return None
        data = sys.stdin.buffer.read(length)
        if not data or len(data) < length:
            return None
        return json.loads(data.decode("utf-8"))

    # ---- helpers ---------------------------------------------------------

    def source_path(self):
        if self.stop_path:
            return self.stop_path
        return self.program or os.path.abspath("mock_program.py")

    def current_line(self):
        return self.stop_line

    def send_stopped(self, reason):
        self.stopped = True
        self.event(
            "stopped",
            {
                "reason": reason,
                "threadId": 1,
                "description": "Paused on %s" % reason,
                "text": "mock stop at line %d" % self.stop_line,
                "allThreadsStopped": True,
            },
        )

    def emit_output(self, text, category="stdout"):
        self.event("output", {"category": category, "output": text})

    # ---- request handlers ------------------------------------------------

    def handle(self, req):
        command = req.get("command", "")
        args = req.get("arguments") or {}

        if command == "initialize":
            self.respond(
                req,
                {
                    "supportsConfigurationDoneRequest": True,
                    "supportsTerminateRequest": True,
                    "supportsRestartRequest": False,
                    "supportsConditionalBreakpoints": True,
                    "supportsHitConditionalBreakpoints": True,
                    "supportsLogPoints": True,
                    "supportsEvaluateForHovers": True,
                    "supportsStepBack": False,
                    "exceptionBreakpointFilters": [],
                },
            )
        elif command in ("launch", "attach"):
            self.program = args.get("program") or self.program
            self.respond(req)
            if not self.initialized_sent:
                self.initialized_sent = True
                self.event("initialized")
        elif command == "setBreakpoints":
            source = args.get("source") or {}
            path = source.get("path")
            raw_bps = args.get("breakpoints")
            if raw_bps is None:
                raw_bps = [{"line": l} for l in args.get("lines", [])]
            lines = []
            result = []
            for bp in raw_bps:
                line = int(bp.get("line", 1))
                lines.append(line)
                result.append({"id": len(lines), "verified": True, "line": line})
            if path:
                self.breakpoints[path] = lines
                self.raw_breakpoints[path] = raw_bps
                if lines:
                    self.stop_path = path
                    self.stop_line = lines[0]
            self.respond(req, {"breakpoints": result})
        elif command == "setExceptionBreakpoints":
            self.respond(req, {"breakpoints": []})
        elif command == "configurationDone":
            self.respond(req)
            self.emit_output("mock debuggee started\n", "console")
            reason = "breakpoint"
            # Find a configured breakpoint even if setBreakpoints came first.
            if not self.stop_path:
                for path, lines in self.breakpoints.items():
                    if lines:
                        self.stop_path = path
                        self.stop_line = lines[0]
                        break
            if self.stop_path is None:
                self.stop_path = self.program or os.path.abspath("mock_program.py")
                self.stop_line = int(os.environ.get("MOCK_DAP_STOP_LINE", "1"))
                reason = "entry"
            self.send_stopped(reason)
        elif command == "threads":
            self.respond(req, {"threads": [{"id": 1, "name": "Main Thread"}]})
        elif command == "stackTrace":
            path = self.source_path()
            line = self.current_line()
            frames = [
                {
                    "id": 100,
                    "name": "main",
                    "source": {"name": os.path.basename(path), "path": path},
                    "line": line,
                    "column": 1,
                },
                {
                    "id": 101,
                    "name": "caller",
                    "source": {"name": os.path.basename(path), "path": path},
                    "line": max(1, line - 1),
                    "column": 1,
                },
            ]
            self.respond(req, {"stackFrames": frames, "totalFrames": len(frames)})
        elif command == "scopes":
            frame_id = args.get("frameId")
            if frame_id == 101:
                scopes = [
                    {
                        "name": "Caller Locals",
                        "variablesReference": 3000,
                        "expensive": False,
                    }
                ]
            else:
                scopes = [
                    {
                        "name": "Locals",
                        "variablesReference": 1000,
                        "expensive": False,
                    },
                    {
                        "name": "Globals",
                        "variablesReference": 2000,
                        "expensive": False,
                    },
                ]
            self.respond(req, {"scopes": scopes})
        elif command == "variables":
            ref = args.get("variablesReference")
            if ref == 1000:
                variables = [
                    {
                        "name": "x",
                        "value": "42",
                        "type": "int",
                        "variablesReference": 0,
                    },
                    {
                        "name": "msg",
                        "value": '"hello"',
                        "type": "str",
                        "variablesReference": 0,
                    },
                ]
            elif ref == 2000:
                variables = [
                    {"name": "g", "value": "7", "type": "int", "variablesReference": 0}
                ]
            elif ref == 3000:
                variables = [
                    {"name": "arg", "value": "arg", "type": "str", "variablesReference": 0}
                ]
            else:
                variables = []
            self.respond(req, {"variables": variables})
        elif command == "evaluate":
            expr = args.get("expression", "")
            if expr.strip() == "__breakpoints__":
                result = json.dumps(
                    {path: self.raw_breakpoints.get(path, []) for path in sorted(self.raw_breakpoints)}
                )
                vtype = "json"
            elif expr.strip() == "unknown_var":
                self.respond(
                    req,
                    success=False,
                    message="NameError: name 'unknown_var' is not defined",
                )
                return
            elif expr.strip() == "x":
                result = "42"
                vtype = "int"
            elif expr.strip() == "msg":
                result = '"hello"'
                vtype = "str"
            else:
                result = "eval:" + expr
                vtype = "str"
            self.respond(req, {"result": result, "type": vtype, "variablesReference": 0})
        elif command in ("next", "stepIn", "stepOut"):
            self.respond(req)
            if command == "stepIn":
                self.stop_line += 1
            elif command == "stepOut":
                self.stop_line += 2
            else:
                self.stop_line += 1
            self.send_stopped("step")
        elif command == "continue":
            self.respond(req, {"allThreadsContinued": True})
            self.stopped = False
            self.emit_output("hello from debuggee\n", "stdout")
            self.event("terminated", {"restart": False})
        elif command == "pause":
            self.respond(req)
            self.send_stopped("pause")
        elif command == "terminate":
            self.respond(req)
            self.event("terminated", {"restart": False})
        elif command == "restart":
            self.respond(req)
            self.send_stopped("entry")
        elif command == "disconnect":
            self.respond(req)
            self.event("terminated", {"restart": False})
        elif command == "source":
            self.respond(req, {"content": ""})
        else:
            self.respond(req, {})


def main():
    server = Server()
    # Ignore SIGPIPE-ish errors and exit cleanly when stdin closes.
    try:
        while True:
            req = server.read()
            if req is None:
                break
            server.handle(req)
    except (BrokenPipeError, KeyboardInterrupt):
        pass
    except Exception as exc:  # pragma: no cover - debugging aid for tests
        sys.stderr.write("mock_dap error: %r\n" % (exc,))
        sys.stderr.flush()
        raise


if __name__ == "__main__":
    main()
