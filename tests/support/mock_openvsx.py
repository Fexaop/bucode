#!/usr/bin/env python3
"""Tiny local Open VSX-compatible server for marketplace tests.

Usage: ``mock_openvsx.py VSIX [VERSION [DISPLAY_NAME]] [options]``

The search endpoint filters the single fixture extension by the ``query``
parameter against namespace/name/displayName/description (returning zero
results when nothing matches). Downloads are served only for the configured
version and canonical file name, so a stale/mismatched download URL yields a
404.

Options for exercising failure paths:
  ``--fail-search`` / ``--search-status=N``   (default 500) fail searches
  ``--fail-download`` / ``--download-status=N`` (default 500) fail downloads
  ``--query-fail=SENTINEL`` fail searches whose query equals SENTINEL

Sending ``query=mock-fail-search`` also forces a 500 response before any
custom query sentinel is checked.
"""
import http.server
import json
import socketserver
import sys
from urllib.parse import parse_qs, unquote, urlparse

NAMESPACE = "acme"
NAME = "market"
DESCRIPTION = "Installed from mock Open VSX"

args = sys.argv[1:]
positional = []
search_status = None
download_status = None
query_fail = None

i = 0
while i < len(args):
    arg = args[i]
    if arg == "--fail-search":
        search_status = search_status or 500
    elif arg.startswith("--search-status="):
        search_status = int(arg.split("=", 1)[1])
    elif arg == "--search-status" and i + 1 < len(args):
        i += 1
        search_status = int(args[i])
    elif arg == "--fail-download":
        download_status = download_status or 500
    elif arg.startswith("--download-status="):
        download_status = int(arg.split("=", 1)[1])
    elif arg == "--download-status" and i + 1 < len(args):
        i += 1
        download_status = int(args[i])
    elif arg.startswith("--query-fail="):
        query_fail = arg.split("=", 1)[1]
    elif arg == "--query-fail" and i + 1 < len(args):
        i += 1
        query_fail = args[i]
    elif arg.startswith("--"):
        sys.stderr.write(f"unknown option: {arg}\n")
        raise SystemExit(2)
    else:
        positional.append(arg)
    i += 1

if not positional:
    sys.stderr.write("usage: mock_openvsx.py VSIX [VERSION [DISPLAY_NAME]] [options]\n")
    raise SystemExit(2)
vsix_path = positional[0]
version = positional[1] if len(positional) > 1 else "2.0.0"
display_name = positional[2] if len(positional) > 2 else "Marketplace Demo"
with open(vsix_path, "rb") as fh:
    vsix_bytes = fh.read()

SEARCH_EXTENSION = {
    "namespace": NAMESPACE,
    "name": NAME,
    "displayName": display_name,
    "description": DESCRIPTION,
    "version": version,
    "downloadCount": 1234,
    "averageRating": 4.5,
}


def query_matches(query):
    terms = query.lower().split()
    if not terms:
        return True
    haystack = " ".join(
        str(SEARCH_EXTENSION.get(key, ""))
        for key in ("namespace", "name", "displayName", "description")
    ).lower()
    return all(term in haystack for term in terms)


def send_json(handler, status, payload):
    body = json.dumps(payload).encode("utf-8")
    handler.send_response(status)
    handler.send_header("Content-Type", "application/json")
    handler.send_header("Content-Length", str(len(body)))
    handler.end_headers()
    handler.wfile.write(body)


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        parsed = urlparse(self.path)
        path = unquote(parsed.path)
        params = parse_qs(parsed.query)

        if path == "/api/-/search":
            query = params.get("query", [""])[0]
            if query == "mock-fail-search" or (query_fail is not None and query == query_fail):
                send_json(self, search_status or 500, {"error": "mock search failure"})
                return
            if search_status is not None:
                send_json(self, search_status, {"error": "mock search failure"})
                return
            matches = query_matches(query)
            payload = {
                "totalSize": 1 if matches else 0,
                "extensions": [SEARCH_EXTENSION] if matches else [],
            }
            send_json(self, 200, payload)
            return

        if path.startswith(f"/api/{NAMESPACE}/{NAME}/") and path.endswith(".vsix"):
            if download_status is not None:
                send_json(self, download_status, {"error": "mock download failure"})
                return
            expected = (
                f"/api/{NAMESPACE}/{NAME}/{version}/file/{NAMESPACE}.{NAME}-{version}.vsix"
            )
            if path != expected:
                send_json(
                    self,
                    404,
                    {
                        "error": "unknown extension file",
                        "requested": path,
                        "expected": expected,
                    },
                )
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(len(vsix_bytes)))
            self.end_headers()
            self.wfile.write(vsix_bytes)
            return

        send_json(self, 404, {"error": "not found", "path": path})

    def log_message(self, fmt, *args):
        pass


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True

server = Server(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
