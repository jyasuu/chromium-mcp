#!/usr/bin/env python3
"""Tiny static server + /api/next echo endpoint for e2e tests."""
import http.server, json, os, sys, threading

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "site")

import re
HITS = []   # every GET path the server saw (tests assert what was NOT requested)

class H(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **k): super().__init__(*a, directory=ROOT, **k)
    def log_message(self, *a): pass
    def end_headers(self):
        # Tests rewrite files between navigations: never let Chrome serve a stale copy.
        self.send_header("Cache-Control", "no-store")
        super().end_headers()
    def do_GET(self):
        HITS.append(self.path)
        path = self.path.split("?")[0]
        if path == "/api/products":
            out = json.dumps({"items": ["pen", "ink"]}).encode()
            self.send_response(200); self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(out))); self.end_headers(); self.wfile.write(out); return
        if path == "/api/slow":      # /api/slow?ms=700 answers after a delay
            import time, urllib.parse
            ms = int(urllib.parse.parse_qs(self.path.partition("?")[2]).get("ms", ["500"])[0])
            time.sleep(ms / 1000)
            out = b'{"slow":true}'
            self.send_response(200); self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(out))); self.end_headers(); self.wfile.write(out); return
        if re.fullmatch(r"/shop/product/\d+", path):
            self.path = "/shop/product.html"
        return super().do_GET()
    def do_POST(self):
        HITS.append(self.path)
        n = int(self.headers.get("content-length", 0)); body = self.rfile.read(n)
        data = json.loads(body or b"{}")
        out = json.dumps({"ok": True, "email": data.get("email")}).encode()
        self.send_response(200); self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(out))); self.end_headers(); self.wfile.write(out)

def start(port=8123):
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", port), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv

if __name__ == "__main__":
    start(int(sys.argv[1]) if len(sys.argv) > 1 else 8123); threading.Event().wait()
