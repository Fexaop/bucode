#!/usr/bin/env python3
"""Tiny local Open VSX-compatible server for marketplace tests."""
import http.server
import json
import socketserver
import sys

vsix_path = sys.argv[1]
version = sys.argv[2] if len(sys.argv) > 2 else '2.0.0'
display_name = sys.argv[3] if len(sys.argv) > 3 else 'Marketplace Demo'
with open(vsix_path, 'rb') as fh:
    vsix_bytes = fh.read()

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.startswith('/api/-/search'):
            payload = {
                'totalSize': 1,
                'extensions': [
                    {
                        'namespace': 'acme',
                        'name': 'market',
                        'displayName': display_name,
                        'description': 'Installed from mock Open VSX',
                        'version': version,
                        'downloadCount': 1234,
                        'averageRating': 4.5,
                    }
                ],
            }
            body = json.dumps(payload).encode('utf-8')
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if self.path.startswith('/api/acme/market/') and self.path.endswith('.vsix'):
            self.send_response(200)
            self.send_header('Content-Type', 'application/octet-stream')
            self.send_header('Content-Length', str(len(vsix_bytes)))
            self.end_headers()
            self.wfile.write(vsix_bytes)
            return
        self.send_response(404)
        self.end_headers()

    def log_message(self, fmt, *args):
        pass

class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True

server = Server(('127.0.0.1', 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
