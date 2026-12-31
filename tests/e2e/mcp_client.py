"""Minimal MCP stdio client for e2e tests."""
import json, os, select, subprocess

class Mcp:
    def __init__(self, args, env=None, binary="./target/debug/chromium-mcp", cwd=None, stderr=None):
        e = dict(os.environ)
        for k in list(e):
            if k.startswith("CHROMIUM_MCP_"): e.pop(k, None)
        e.update(env or {})
        self.p = subprocess.Popen([binary, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=stderr or subprocess.DEVNULL, env=e, text=True, cwd=cwd)
        self.n = 0
        self._rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                 "clientInfo": {"name": "e2e", "version": "0"}})
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _send(self, m): self.p.stdin.write(json.dumps(m) + "\n"); self.p.stdin.flush()

    def _rpc(self, method, params=None, timeout=60):
        self.n += 1
        self._send({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params or {}})
        while True:
            r, _, _ = select.select([self.p.stdout], [], [], timeout)
            if not r: raise TimeoutError(method)
            msg = json.loads(self.p.stdout.readline())
            if msg.get("id") == self.n: return msg

    def tools(self): return sorted(t["name"] for t in self._rpc("tools/list")["result"]["tools"])

    def call(self, _tool, **args):
        """Returns (is_error, text). JSON-RPC errors count as errors."""
        m = self._rpc("tools/call", {"name": _tool, "arguments": args})
        if "error" in m: return True, m["error"]["message"]
        res = m["result"]
        text = "\n".join(c.get("text", "") for c in res.get("content", []) if c.get("type") == "text")
        return bool(res.get("isError")), text

    def close(self):
        try: self.call("close_browser")
        except Exception: pass
        self.p.kill()
