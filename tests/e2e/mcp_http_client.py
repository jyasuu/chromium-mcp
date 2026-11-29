"""Minimal MCP client for the Streamable HTTP transport (stdlib only)."""
import http.client, json

class McpHttp:
    def __init__(self, host="127.0.0.1", port=8788, path="/mcp"):
        self.host, self.port, self.path = host, port, path
        self.sid = None
        self.n = 0
        r = self._post({"jsonrpc": "2.0", "id": self._id(), "method": "initialize",
                        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                                   "clientInfo": {"name": "e2e-http", "version": "0"}}})
        self.init = r
        self._post({"jsonrpc": "2.0", "method": "notifications/initialized"}, expect_body=False)

    def _id(self):
        self.n += 1
        return self.n

    def _post(self, msg, expect_body=True, timeout=90):
        c = http.client.HTTPConnection(self.host, self.port, timeout=timeout)
        h = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
        if self.sid: h["Mcp-Session-Id"] = self.sid
        c.request("POST", self.path, json.dumps(msg), h)
        resp = c.getresponse()
        sid = resp.getheader("Mcp-Session-Id")
        if sid: self.sid = sid
        ctype = resp.getheader("Content-Type") or ""
        raw = resp.read().decode()
        c.close()
        if not expect_body: return None
        if resp.status >= 400: raise RuntimeError(f"HTTP {resp.status}: {raw[:300]}")
        if "text/event-stream" in ctype:
            for block in raw.split("\n\n"):
                datas = [l[5:].strip() for l in block.splitlines() if l.startswith("data:")]
                if datas:
                    try: m = json.loads("".join(datas))
                    except ValueError: continue
                    if m.get("id") == msg.get("id"): return m
            raise RuntimeError("no matching SSE message: " + raw[:300])
        return json.loads(raw)

    def rpc(self, method, params=None):
        return self._post({"jsonrpc": "2.0", "id": self._id(), "method": method, "params": params or {}})

    def tools(self): return sorted(t["name"] for t in self.rpc("tools/list")["result"]["tools"])

    def call(self, _tool, **args):
        m = self.rpc("tools/call", {"name": _tool, "arguments": args})
        if "error" in m: return True, m["error"]["message"]
        res = m["result"]
        return bool(res.get("isError")), "\n".join(c.get("text", "") for c in res.get("content", []) if c.get("type") == "text")

    def close(self):
        if self.sid:
            try:
                c = http.client.HTTPConnection(self.host, self.port, timeout=5)
                c.request("DELETE", self.path, headers={"Mcp-Session-Id": self.sid}); c.getresponse().read(); c.close()
            except Exception: pass
