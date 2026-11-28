import json, os, re, subprocess, sys, time
sys.path.insert(0, os.path.dirname(__file__))
from server import start
from mcp_client import Mcp

BASE = "http://127.0.0.1:8123"
start(8123)
CH = {"CHROME_PATH": os.environ["CHROME_PATH"]}
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail[:500]}"))
    if not cond: fails.append(name)
def ref_of(snap, pat): return re.search(pat + r'.*?\[ref=(e\d+)\]', snap).group(1)

# ---- 0. flags without the feature must refuse to start
p = subprocess.run(["./target/debug/chromium-mcp", "--allow-origin", "x.test"], capture_output=True, text=True, timeout=10)
check("guard flags without --enable guardrails fail fast", p.returncode != 0 and "--enable guardrails" in p.stderr, p.stderr)

# ---- 1. origin allow-list, risky clicks
m = Mcp(["--enable", "snapshot,guardrails", "--allow-origin", "127.0.0.1", "--deny-url-pattern", "/danger.html"], env=CH)
try:
    check("guardrails tools listed", {"guardrails_status", "guardrails_confirm"} <= set(m.tools()))
    err, st = m.call("guardrails_status"); print(st)
    check("status shows policy", "allow-origin: 127.0.0.1" in st and "/danger.html" in st, st)

    err, t = m.call("navigate", url="https://example.org/")
    check("navigate outside allow-list rejected", err and "outside --allow-origin" in t, t)
    err, t = m.call("navigate", url=BASE + "/danger.html")
    check("deny pattern rejected", err and "--deny-url-pattern" in t, t)
    err, t = m.call("navigate", url=BASE + "/index.html"); check("allowed navigate", not err, t)

    # a click on an off-list link is stopped at the network layer
    err, snap = m.call("snapshot", interactive_only=True)
    err, t = m.call("click_ref", ref=ref_of(snap, r'link "External"'))
    print("click external ->", t)
    err, url = m.call("get_url")
    print("url after blocked click:", url)
    check("blocked link click leaves page unchanged", "127.0.0.1:8123/index.html" in url, url)
    err, st = m.call("guardrails_status")
    check("blocked navigation is recorded", "example.org" in st.split("blocked navigations:")[1], st)
    # the page is still usable afterwards
    err, snap = m.call("snapshot"); check("page still works after block", 'heading "Checkout"' in snap, snap)

    # deny pattern also stops in-page navigation
    err, snap = m.call("snapshot", interactive_only=True)
    m.call("click_ref", ref=ref_of(snap, r'link "Account"'))
    err, url = m.call("get_url")
    check("denied in-page link not followed", "danger.html" not in url, url)

    # risky click flow (ref based)
    err, snap = m.call("snapshot", interactive_only=True)
    delete = ref_of(snap, r'button "Delete account"')
    err, t = m.call("click_ref", ref=delete)
    check("risky click_ref blocked", err and "guardrails_confirm" in t, t)
    err, v = m.call("get_text", selector="#result"); check("blocked click had no effect", "DELETED" not in v, v)
    err, t = m.call("guardrails_confirm", note="e2e test"); check("confirm ok", not err, t)
    err, t = m.call("click_ref", ref=delete); check("approved click goes through", not err, t)
    err, v = m.call("get_text", selector="#result"); check("approved click took effect", "ACCOUNT DELETED" in v, v)
    err, t = m.call("click_ref", ref=delete); check("approval is single-use", err, t)
    # css click path
    err, t = m.call("click", selector="#del"); check("risky CSS click blocked", err and "destructive" in t, t)
    err, t = m.call("click", selector="#next"); check("harmless CSS click allowed", not err, t)
finally:
    m.close()

# ---- 2. step budget
m = Mcp(["--enable", "guardrails", "--max-steps", "3"], env=CH)
try:
    err, t = m.call("navigate", url=BASE + "/index.html"); check("step 1 shows remaining", "[steps remaining: 2]" in t, t)
    err, t = m.call("get_text", selector="h1"); check("reads are free", not err and "remaining" not in t, t)
    err, t = m.call("eval_js", script="1+1"); check("step 2", "[steps remaining: 1]" in t, t)
    err, t = m.call("eval_js", script="2+2"); check("step 3", "[steps remaining: 0]" in t, t)
    err, t = m.call("eval_js", script="3+3"); check("step 4 refused", err and "budget exhausted" in t, t)
    err, t = m.call("navigate", url=BASE + "/about.html"); check("navigate refused too", err and "budget exhausted" in t, t)
    err, t = m.call("get_text", selector="h1"); check("reading still works when exhausted", not err and "Checkout" in t, t)
    err, st = m.call("guardrails_status"); check("status: 0 remaining", "0 remaining of 3" in st, st)
finally:
    m.close()

# ---- 3. read-only
m = Mcp(["--enable", "snapshot,guardrails", "--read-only", "--max-steps", "10"], env=CH)
try:
    err, t = m.call("navigate", url=BASE + "/index.html"); check("read-only: navigate ok", not err, t)
    err, snap = m.call("snapshot", interactive_only=True); check("read-only: snapshot ok", not err, snap)
    for name, args in [("click", {"selector": "#next"}), ("type_text", {"selector": "#email", "text": "x"}),
                       ("eval_js", {"script": "1"}), ("click_ref", {"ref": "e1"}),
                       ("type_ref", {"ref": "e1", "text": "x"}), ("webmcp_call_tool", {"name": "x"})]:
        err, t = m.call(name, **args)
        check(f"read-only blocks {name}", err and "--read-only" in t, t)
    err, st = m.call("guardrails_status"); check("blocked actions cost no steps", "9 remaining of 10" in st, st)
finally:
    m.close()

# ---- 4. default surface unchanged
m = Mcp([], env=CH)
try:
    t = m.tools(); check("default: no guardrails tools", "guardrails_status" not in t and len(t) == 12, str(t))
    err, r = m.call("navigate", url=BASE + "/index.html"); check("default navigate has no budget footer", "remaining" not in r, r)
    err, r = m.call("click", selector="#del"); check("default: risky click NOT blocked", not err, r)
finally:
    m.close()
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
