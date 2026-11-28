"""Tool profiles / --hide-tools. Protocol level: needs no browser."""
import json, os, subprocess, sys
sys.path.insert(0, os.path.dirname(__file__))
from mcp_client import Mcp

def listing(args, env=None):
    m = Mcp(args, env=env)
    try:
        tools = m._rpc("tools/list")["result"]["tools"]
        return {t["name"] for t in tools}, len(json.dumps(tools)), m
    except Exception:
        m.p.kill(); raise

fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail}"))
    if not cond: fails.append(name)

CORE = {"click", "close_browser", "eval_js", "get_content", "get_text", "get_url", "navigate", "pdf",
        "screenshot", "type_text", "webmcp_call_tool", "webmcp_list_tools"}
HEAVY = {"pdf", "screenshot", "webmcp_list_tools", "webmcp_call_tool"}

base, base_sz, m = listing([]); m.p.kill()
check("default = full: nothing hidden", base == CORE)
t, sz, m = listing(["--tools", "full"]); m.p.kill(); check("--tools full == default", t == base)

t, sz, m = listing(["--tools", "explore"]); m.p.kill()
check("explore (no snapshot/locators): hides only the heavy tools, keeps get_content", t == CORE - HEAVY, str(sorted(t ^ CORE)))
t, sz, m = listing(["--tools", "explore", "--enable", "snapshot"]); m.p.kill()
check("explore + snapshot: also hides get_content, keeps snapshot tools", "get_content" not in t and {"snapshot", "click_ref"} <= t and "eval_js" in t and not (HEAVY & t), str(sorted(t)))
t, sz, m = listing(["--tools", "explore", "--enable", "locators"]); m.p.kill()
check("explore + locators: get_content hidden, get_content_clean kept", "get_content" not in t and "get_content_clean" in t, str(sorted(t)))
t, sz, m = listing(["--tools", "minimal"]); m.p.kill()
check("minimal: also hides eval_js", t == CORE - HEAVY - {"eval_js"}, str(sorted(t)))
t, sz, m = listing([], {"CHROMIUM_MCP_TOOLS": "minimal"}); m.p.kill(); check("env var CHROMIUM_MCP_TOOLS", "eval_js" not in t)

t, sz, m = listing(["--hide-tools", "pdf,get_text"]); m.p.kill()
check("--hide-tools hides exactly the named tools", t == CORE - {"pdf", "get_text"}, str(sorted(t ^ CORE)))
t, sz, m = listing(["--enable", "network", "--hide-tools", "network_get_body"]); m.p.kill()
check("--hide-tools works on feature tools", "network_log" in t and "network_get_body" not in t)
t, sz, m = listing(["--tools", "minimal", "--hide-tools", "navigate"]); m.p.kill()
check("profile and --hide-tools combine", "navigate" not in t and "eval_js" not in t)

p = subprocess.run(["./target/debug/chromium-mcp", "--hide-tools", "nope"], capture_output=True, text=True, timeout=10)
check("unknown --hide-tools name refuses to start and lists valid names", p.returncode != 0 and "unknown tool `nope`" in p.stderr and "navigate" in p.stderr, p.stderr)
p = subprocess.run(["./target/debug/chromium-mcp", "--hide-tools", "snapshot"], capture_output=True, text=True, timeout=10)
check("hiding a tool of a disabled feature is also an error", p.returncode != 0 and "unknown tool" in p.stderr, p.stderr)

# a hidden tool really is unreachable
t, sz, m = listing(["--tools", "minimal"])
try:
    m._send({"jsonrpc": "2.0", "id": 99, "method": "tools/call", "params": {"name": "eval_js", "arguments": {"script": "1"}}})
    import select, json as j
    r, _, _ = select.select([m.p.stdout], [], [], 10)
    resp = j.loads(m.p.stdout.readline())
    check("calling a hidden tool fails", "error" in resp or resp.get("result", {}).get("isError"), str(resp)[:300])
finally:
    m.p.kill()

# the point of it all: size of tools/list
ALL = ["--enable", "all"]
_, full_sz, m = listing(ALL); m.p.kill()
_, ex_sz, m = listing(ALL + ["--tools", "explore"]); m.p.kill()
_, min_sz, m = listing(ALL + ["--tools", "minimal"]); m.p.kill()
print(f"tools/list size (bytes): default={base_sz}  all-features full={full_sz}  explore={ex_sz}  minimal={min_sz}")
check("explore shrinks the list", ex_sz < full_sz, f"{ex_sz} vs {full_sz}")
check("minimal shrinks it further", min_sz < ex_sz, f"{min_sz} vs {ex_sz}")
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
