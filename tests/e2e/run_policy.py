"""Action policy, confirm-actions, content boundaries, config trust."""
import json, os, re, subprocess, sys, tempfile
sys.path.insert(0, os.path.dirname(__file__))
from server import start, HITS
from mcp_client import Mcp

BASE = "http://127.0.0.1:8123"
start(8123)
BIN = os.path.abspath("./target/debug/chromium-mcp")
TMP = tempfile.mkdtemp(prefix="chromium-mcp-policy-")
HOME = os.path.join(TMP, "home"); os.makedirs(HOME)
CH = {"CHROME_PATH": os.environ["CHROME_PATH"], "HOME": HOME}
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail[:500]}"))
    if not cond: fails.append(name)

def refuses(name, args, needle, **kw):
    p = subprocess.run([BIN, *args], capture_output=True, text=True, timeout=10,
                       env={**os.environ, **CH}, **kw)
    check(name, p.returncode != 0 and needle in p.stderr, p.stderr)

# ---- 0. fail-fast validation
refuses("confirm-actions without --enable guardrails fails",
        ["--confirm-actions", "eval"], "--enable guardrails")
refuses("action-policy without --enable guardrails fails",
        ["--action-policy", "/nonexistent.json"], "--enable guardrails")
refuses("confirm-actions typo fails",
        ["--enable", "guardrails", "--confirm-actions", "evla"], "unknown action")
refuses("confirm-actions cannot gate confirm itself",
        ["--enable", "guardrails", "--confirm-actions", "confirm"], "cannot include")
bad = os.path.join(TMP, "bad-policy.json"); open(bad, "w").write('{"deny":["evla"]}')
refuses("policy typo fails",
        ["--enable", "guardrails", "--action-policy", bad], "unknown action")

# ---- 1. policy deny + confirm-actions flow
policy = os.path.join(TMP, "policy.json")
open(policy, "w").write(json.dumps({"default": "allow", "deny": ["eval"]}))
m = Mcp(["--enable", "snapshot,guardrails", "--action-policy", policy,
         "--confirm-actions", "fill"], env=CH)
try:
    err, st = m.call("guardrails_status")
    check("status shows policy + confirm", "action-policy: default allow" in st
          and "deny [eval]" in st and "confirm-actions: fill" in st, st)
    err, t = m.call("navigate", url=BASE + "/index.html"); check("navigate ok", not err, t)
    err, t = m.call("eval_js", script="1+1")
    check("eval denied by policy", err and "--action-policy" in t, t)
    err, t = m.call("type_text", selector="#email", text="a@b.co")
    check("fill needs confirmation, not run", err and "confirmation required" in t, t)
    err, v = m.call("get_text", selector="#email")
    err, t = m.call("guardrails_confirm", note="e2e")
    check("confirm approves pending", not err and "type_text" in t, t)
    err, t = m.call("type_text", selector="#email", text="a@b.co")
    check("approved fill runs", not err, t)
    err, t = m.call("type_text", selector="#email", text="x@y.z")
    check("approval is single-use", err and "confirmation required" in t, t)
    # risky-click approval still works when no confirm request is pending
    # (the pending fill request above would be approved first, so use a
    # fresh server for that path -- covered by run_guardrails.py)
finally:
    m.close()

# ---- 2. default-deny policy
open(policy, "w").write(json.dumps(
    {"default": "deny", "allow": ["navigate", "snapshot", "get", "confirm"]}))
m = Mcp(["--enable", "snapshot,guardrails", "--action-policy", policy], env=CH)
try:
    err, t = m.call("navigate", url=BASE + "/index.html"); check("default-deny: navigate allowed", not err, t)
    err, snap = m.call("snapshot", interactive_only=True)
    check("default-deny: snapshot allowed", not err and 'button "Next"' in snap, snap)
    err, t = m.call("click", selector="#next")
    check("default-deny: click denied", err and "not in the allow list" in t, t)
    err, t = m.call("get_text", selector="h1")
    check("default-deny: get allowed", not err and "Checkout" in t, t)
finally:
    m.close()

# ---- 3. content boundaries
m = Mcp(["--enable", "snapshot", "--content-boundaries"], env=CH)
try:
    m.call("navigate", url=BASE + "/index.html")
    err, t = m.call("get_text")
    mm = re.match(r"--- CHROMIUM_MCP_PAGE_CONTENT nonce=([0-9a-f]{32}) "
                  r"origin=http://127\.0\.0\.1:8123 ---\n(.*)\n"
                  r"--- END_CHROMIUM_MCP_PAGE_CONTENT nonce=\1 ---$", t, re.S)
    check("get_text wrapped with nonce + origin", bool(mm), t[:300])
    check("page text inside markers", bool(mm) and "Checkout" in mm.group(2), t[:300])
    err, snap = m.call("snapshot", interactive_only=True)
    check("snapshot wrapped, same nonce", bool(mm) and f"nonce={mm.group(1)}" in snap, snap[:300])
    err, t = m.call("eval_js", script="document.title")
    check("eval_js wrapped", "CHROMIUM_MCP_PAGE_CONTENT" in t and "Test Shop" in t, t)
finally:
    m.close()
m = Mcp([], env=CH)
try:
    m.call("navigate", url=BASE + "/index.html")
    err, t = m.call("get_text", selector="h1")
    check("default: no boundary markers", "CHROMIUM_MCP_PAGE_CONTENT" not in t, t)
finally:
    m.close()

# ---- 4. project config trust: safe keys honoured, sensitive ignored
proj = os.path.join(TMP, "proj"); os.makedirs(proj)
open(os.path.join(proj, "chromium-mcp.json"), "w").write(json.dumps({
    "max-output-chars": 20,
    "enable": ["guardrails"],
    "confirm-actions": ["eval"],
    "allow-origin": ["evil.test"],
}))
errlog = open(os.path.join(TMP, "proj-stderr.log"), "w+")
m = Mcp([], env=CH, binary=BIN, cwd=proj, stderr=errlog)
try:
    check("project config cannot enable features",
          "guardrails_status" not in m.tools(), str(m.tools()))
    err, t = m.call("navigate", url=BASE + "/index.html")
    check("project config cannot set allow-origin", not err, t)
    err, t = m.call("eval_js", script="1+1")
    check("project config cannot set confirm-actions", not err and t.strip() == "2", t)
    err, t = m.call("get_text")
    check("project safe key max-output-chars honoured", "truncated" in t, t)
finally:
    m.close()
errlog.flush(); errlog.seek(0); log = errlog.read()
check("ignored project keys warned", "ignoring untrusted project-config keys" in log
      and "confirm-actions" in log, log[-500:])

# ---- 5. trusted --config: all keys, CLI still wins
trusted = os.path.join(TMP, "trusted.json")
open(trusted, "w").write(json.dumps({
    "enable": ["guardrails"], "confirm-actions": ["eval"], "max-output-chars": 20}))
m = Mcp(["--config", trusted, "--max-output-chars", "0"], env=CH, binary=BIN, cwd=proj)
try:
    check("trusted config enables guardrails", "guardrails_status" in m.tools(), str(m.tools()))
    m.call("navigate", url=BASE + "/index.html")
    err, t = m.call("eval_js", script="1+1")
    check("trusted config confirm-actions enforced",
          err and "confirmation required" in t, t)
    err, t = m.call("get_text")
    check("CLI --max-output-chars beats config", "truncated" not in t, t)
finally:
    m.close()
open(trusted, "w").write(json.dumps({"allow-origins": ["app.test"]}))
refuses("trusted config unknown key fails", ["--config", trusted], "unknown config key", cwd=proj)

# ---- 6. fence: sub-resources, fetch, WebSocket, beacon, WebRTC, workers
# Allowed host is 127.0.0.1; "localhost" is the same server but a different
# host, so anything that reaches it shows up in HITS.
m = Mcp(["--enable", "guardrails", "--allow-origin", "127.0.0.1"], env=CH)
try:
    err, t = m.call("navigate", url=BASE + "/index.html"); check("fence: navigate allowed host", not err, t)
    HITS.clear()
    script = r"""(async () => {
      const out = {};
      const attempt = async (name, fn) => { try { out[name] = await fn(); } catch (e) { out[name] = 'err ' + e.name; } };
      await attempt('fetchEvil', async () => 'ok ' + (await fetch('http://localhost:8123/api/products?from=fetch')).status);
      await attempt('fetchSame', async () => 'ok ' + (await fetch('/api/products?from=same')).status);
      await attempt('imgEvil', () => new Promise(res => {
        const i = new Image(); i.onload = () => res('loaded'); i.onerror = () => res('err');
        i.src = 'http://localhost:8123/api/products?from=img'; setTimeout(() => res('timeout'), 3000);
      }));
      await attempt('wsEvil', async () => { new WebSocket('ws://localhost:8123/ws-evil'); return 'constructed'; });
      await attempt('wsSame', async () => { const w = new WebSocket('ws://127.0.0.1:8123/ws-same'); w.close(); return 'constructed'; });
      out.beaconEvil = navigator.sendBeacon('http://localhost:8123/api/next?from=beacon', '{}');
      out.beaconSame = navigator.sendBeacon('/api/next?from=beacon-same', '{}');
      await attempt('esEvil', async () => { new EventSource('http://localhost:8123/api/products?from=es'); return 'constructed'; });
      await attempt('rtc', async () => { new RTCPeerConnection(); return 'constructed'; });
      await attempt('sw', async () => { await navigator.serviceWorker.register('/sw.js'); return 'registered'; });
      out.worker = await new Promise(res => {
        const code = "fetch('http://localhost:8123/api/products?from=worker')"
          + ".then(r=>postMessage('ok '+r.status)).catch(e=>postMessage('err'))";
        const w = new Worker(URL.createObjectURL(new Blob([code], {type: 'text/javascript'})));
        w.onmessage = e => res(e.data); w.onerror = () => res('workererror');
        setTimeout(() => res('timeout'), 4000);
      });
      await new Promise(r => setTimeout(r, 300));
      return out;
    })()"""
    err, t = m.call("eval_js", script=script)
    r = json.loads(t) if not err else {}
    check("fence: fetch to other host blocked", r.get("fetchEvil", "").startswith("err"), t)
    check("fence: same-host fetch allowed", r.get("fetchSame") == "ok 200", t)
    check("fence: sub-resource img blocked", r.get("imgEvil") == "err", t)
    check("fence: WebSocket other host blocked", r.get("wsEvil") == "err SecurityError", t)
    check("fence: WebSocket allowed host constructs", r.get("wsSame") == "constructed", t)
    check("fence: sendBeacon other host refused", r.get("beaconEvil") is False, t)
    check("fence: sendBeacon same host sent", r.get("beaconSame") is True, t)
    check("fence: EventSource other host blocked", r.get("esEvil") == "err SecurityError", t)
    check("fence: WebRTC disabled", r.get("rtc") == "err SecurityError", t)
    check("fence: service worker registration refused", r.get("sw") == "err SecurityError", t)
    check("fence: worker fetch blocked", r.get("worker") == "err", t)
    # worker channels: the guard prelude must run inside workers too
    script2 = r"""(async () => {
      const out = {};
      const run = (make, ms) => new Promise(res => {
        let w; try { w = make(); } catch (e) { return res('ctor-err ' + e.name); }
        const port = w.port || w; if (w.port) w.port.start();
        port.onmessage = e => res(e.data);
        w.onerror = e => res('workererror');
        setTimeout(() => res('timeout'), ms || 4000);
      });
      const wsCode = "try{new WebSocket('ws://localhost:8123/ws-in-worker');postMessage('constructed')}"
        + "catch(e){postMessage('err '+e.name)}";
      out.blobWorker = await run(() => new Worker(URL.createObjectURL(new Blob([wsCode], {type:'text/javascript'}))));
      out.urlWorker = await run(() => new Worker('/worker-probe.js'));
      out.moduleWorker = await run(() => new Worker(
        URL.createObjectURL(new Blob([wsCode], {type:'text/javascript'})), {type:'module'}));
      out.sharedWorker = await run(() => new SharedWorker(
        URL.createObjectURL(new Blob(["onconnect=e=>{try{new WebSocket('ws://localhost:8123/ws-shared');e.ports[0].postMessage('constructed')}catch(err){e.ports[0].postMessage('err '+err.name)}}"], {type:'text/javascript'}))));
      const nestedCode = "const inner=new Worker(URL.createObjectURL(new Blob(["
        + JSON.stringify(wsCode) + "],{type:'text/javascript'})));"
        + "inner.onmessage=e=>postMessage(e.data); inner.onerror=()=>postMessage('innererror');";
      out.nestedWorker = await run(() => new Worker(URL.createObjectURL(new Blob([nestedCode], {type:'text/javascript'}))));
      await new Promise(r => setTimeout(r, 300));
      return out;
    })()"""
    err, t = m.call("eval_js", script=script2)
    r = json.loads(t) if not err else {}
    check("fence: blob worker WebSocket blocked", r.get("blobWorker") == "err SecurityError", t)
    check("fence: URL worker WebSocket blocked", isinstance(r.get("urlWorker"), dict) and r["urlWorker"].get("ws") == "err SecurityError", t)
    check("fence: URL worker relative fetch still works", isinstance(r.get("urlWorker"), dict) and r["urlWorker"].get("relFetch") == "ok 200", t)
    check("fence: module worker WebSocket blocked", r.get("moduleWorker") == "err SecurityError", t)
    check("fence: shared worker WebSocket blocked", r.get("sharedWorker") == "err SecurityError", t)
    check("fence: nested worker WebSocket blocked", r.get("nestedWorker") == "err SecurityError", t)
    evil_hits = [h for h in HITS if "from=" in h and "same" not in h and "worker-rel" not in h]
    check("fence: nothing reached the other host", not evil_hits, str(HITS))
    err, st = m.call("guardrails_status")
    check("fence: blocked requests recorded", "blocked requests:" in st and "localhost" in st, st)
finally:
    m.close()

# deny-url-pattern now fences sub-resource requests too
m = Mcp(["--enable", "guardrails", "--deny-url-pattern", "/api/products"], env=CH)
try:
    m.call("navigate", url=BASE + "/index.html")
    err, t = m.call("eval_js", script="(async()=>{try{return 'ok '+(await fetch('/api/products')).status}catch(e){return 'err'}})()")
    check("fence: deny pattern blocks fetch", t.strip() == '"err"', t)
finally:
    m.close()

# ---- 7. review fixes: popup fence, explore file_write, config paths,
# risky pre-approval, boundary completeness, allow-origin validation
refuses("allow-origin with port in host form fails",
        ["--enable", "guardrails", "--allow-origin", "app.test:8080"], "--allow-origin")
refuses("allow-origin with path fails",
        ["--enable", "guardrails", "--allow-origin", "https://app.test/x"], "--allow-origin")

m = Mcp(["--enable", "guardrails,tabs", "--allow-origin", "127.0.0.1"], env=CH)
try:
    m.call("navigate", url=BASE + "/index.html")
    HITS.clear()
    script = r"""(async () => {
      const out = {};
      out.openEvil = window.open('http://localhost:8123/index.html?from=popup') === null ? 'null' : 'opened';
      const a = document.createElement('a');
      a.href = 'http://localhost:8123/index.html?from=blank'; a.target = '_blank';
      a.textContent = 'x'; document.body.appendChild(a); a.click();
      const w2 = window.open('http://127.0.0.1:8123/index.html?from=popup-ok');
      out.openSame = w2 === null ? 'null' : 'opened';
      await new Promise(r => setTimeout(r, 1200));
      if (w2) { try { w2.eval("fetch('http://localhost:8123/api/products?from=popup-fetch')"); } catch (e) {} }
      await new Promise(r => setTimeout(r, 800));
      return out;
    })()"""
    err, t = m.call("eval_js", script=script)
    r = json.loads(t) if not err else {}
    check("popup: window.open off-list blocked", r.get("openEvil") == "null", t)
    check("popup: window.open allowed host opens", r.get("openSame") == "opened", t)
    check("popup: nothing reached the other host",
          not [h for h in HITS if "localhost" in h or "from=popup'" in h or "from=blank" in h or "popup-fetch" in h],
          str(HITS))
    # risky approval cannot be obtained in advance
    err, t = m.call("guardrails_confirm", note="test")
    check("risky: no pre-approval", "Nothing is waiting" in t, t)
finally:
    m.close()

# explore writes files: deny file_write blocks it, read-only skips saving
policy2 = os.path.join(TMP, "policy2.json")
open(policy2, "w").write(json.dumps({"deny": ["file_write"]}))
explore_dir = os.path.join(TMP, "explore-out")
m = Mcp(["--enable", "explore,guardrails", "--action-policy", policy2,
         "--explore-dir", explore_dir], env=CH)
try:
    err, t = m.call("explore", start_url=BASE + "/index.html", max_pages=2)
    check("explore blocked by deny file_write", err and "file_write" in t, t)
    check("explore wrote nothing", not os.path.exists(explore_dir), explore_dir)
finally:
    m.close()

# project config: wrong-typed safe keys ignored (server starts),
# headed from project config can be overridden by --headed=false
proj2 = os.path.join(TMP, "proj2"); os.makedirs(proj2)
open(os.path.join(proj2, "chromium-mcp.json"), "w").write(
    json.dumps({"headed": "yes", "max-output-chars": "big"}))
m = Mcp([], env=CH, binary=BIN, cwd=proj2)
try:
    err, t = m.call("navigate", url=BASE + "/index.html")
    check("project config wrong-typed safe keys ignored", not err, t)
finally:
    m.close()
open(os.path.join(proj2, "chromium-mcp.json"), "w").write(json.dumps({"headed": True}))
m = Mcp(["--headed=false"], env=CH, binary=BIN, cwd=proj2)
try:
    err, t = m.call("navigate", url=BASE + "/index.html")
    check("--headed=false overrides project config", not err, t)
finally:
    m.close()

# trusted config relative paths resolve against the config dir, not cwd:
# home config points at policy.json next to itself; a decoy in cwd must
# not be loaded.
home2 = os.path.join(TMP, "home2"); os.makedirs(os.path.join(home2, ".chromium-mcp"))
open(os.path.join(home2, ".chromium-mcp", "config.json"), "w").write(json.dumps({
    "enable": ["guardrails"], "action-policy": "policy.json"}))
open(os.path.join(home2, ".chromium-mcp", "policy.json"), "w").write(
    json.dumps({"deny": ["eval"]}))
open(os.path.join(proj2, "policy.json"), "w").write(json.dumps({"deny": ["click"]}))
open(os.path.join(proj2, "chromium-mcp.json"), "w").write(json.dumps({}))
m = Mcp([], env={**CH, "HOME": home2}, binary=BIN, cwd=proj2)
try:
    m.call("navigate", url=BASE + "/index.html")
    err, t = m.call("eval_js", script="1+1")
    check("trusted config relative policy path resolves to config dir",
          err and "eval" in t, t)
finally:
    m.close()

# boundary completeness: uimap list, include_network tail, export
m = Mcp(["--enable", "all", "--content-boundaries"], env=CH)
try:
    m.call("navigate", url=BASE + "/index.html")
    err, t = m.call("uimap_get")
    check("uimap_get list wrapped", "CHROMIUM_MCP_PAGE_CONTENT" in t, t[:300])
    err, snap = m.call("snapshot", interactive_only=True)
    mm = re.search(r"\[(e\d+)\][^\n]*Checkout|Checkout[^\n]*\[(e\d+)\]", snap)
    ref = (mm.group(1) or mm.group(2)) if mm else None
    if ref:
        err, t = m.call("click_ref", ref=ref, include_network=True)
        check("include_network tail wrapped",
              "Network triggered" not in t or t.count("CHROMIUM_MCP_PAGE_CONTENT") >= 1, t[:400])
    m.call("record_start")
    m.call("navigate", url=BASE + "/index.html")
    err, t = m.call("export_playwright_test")
    check("export_playwright_test wrapped", "CHROMIUM_MCP_PAGE_CONTENT" in t, t[:300])
    err, t = m.call("network_log")
    check("network_log origin unknown (history)",
          "origin=unknown" in t, t[:300])
finally:
    m.close()

print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
