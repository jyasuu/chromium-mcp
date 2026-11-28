import json, os, re, sys, time
sys.path.insert(0, os.path.dirname(__file__))
from server import start
from mcp_client import Mcp

BASE = "http://127.0.0.1:8123"
start(8123)
m = Mcp(["--enable", "snapshot,network"], env={"CHROME_PATH": os.environ["CHROME_PATH"]})
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail[:500]}"))
    if not cond: fails.append(name)
try:
    check("tools listed", {"network_log", "network_get_body"} <= set(m.tools()), str(m.tools()))
    m.call("navigate", url=BASE + "/index.html")
    err, log = m.call("network_log")
    check("default log hides documents", "no matching requests" in log, log)
    err, log = m.call("network_log", resource_types=["all"])
    check("all types shows the document", "index.html" in log and "[document]" in log, log)

    err, snap = m.call("snapshot", interactive_only=True)
    ref = lambda pat: re.search(pat + r'.*?\[ref=(e\d+)\]', snap).group(1)
    m.call("type_ref", ref=ref(r'textbox "Email"'), text="a@b.co")
    err, out = m.call("click_ref", ref=ref(r'button "Next"'), include_network=True)
    print(out)
    check("include_network reports the API call", "POST http://127.0.0.1:8123/api/next 200" in out, out)
    check("request body captured", '"email":"a@b.co"' in out.replace(" ", ""), out)

    err, log = m.call("network_log", since_last_call=True)
    check("since_last_call first", "/api/next" in log, log)
    err, log = m.call("network_log", since_last_call=True)
    check("since_last_call second is empty", "no matching requests" in log, log)

    err, log = m.call("network_log"); print(log)
    seq = int(re.search(r'#(\d+) POST', log).group(1))
    err, body = m.call("network_get_body", id=seq)
    check("response body readable", '"email": "a@b.co"' in body or '"email":"a@b.co"' in body, body)
    err, e = m.call("network_get_body", id=99999); check("unknown id rejected", err, e)

    m.call("eval_js", script="fetch('/nope.json').then(r => r.status)")
    time.sleep(0.5)
    err, log = m.call("network_log", only_errors=True); print(log)
    check("only_errors shows 404", "/nope.json 404" in log and "/api/next" not in log, log)
    err, log = m.call("network_log", url_contains="api/next"); check("url_contains", "/api/next" in log and "nope" not in log, log)
    err, log = m.call("network_log", body_chars=0); check("body hidden when body_chars=0", "body=" not in log, log)
    err, _ = m.call("network_log", clear=True)
    err, log = m.call("network_log"); check("clear empties the log", "no matching requests" in log, log)

    # include_network without the feature is explained, not an error
finally:
    m.close()

m2 = Mcp(["--enable", "snapshot"], env={"CHROME_PATH": os.environ["CHROME_PATH"]})
try:
    m2.call("navigate", url=BASE + "/index.html")
    err, snap = m2.call("snapshot", interactive_only=True)
    r = re.search(r'button "Next".*?\[ref=(e\d+)\]', snap).group(1)
    err, out = m2.call("click_ref", ref=r, include_network=True)
    check("include_network w/o feature explains", not err and "--enable network" in out, out)
    check("network tools absent w/o feature", "network_log" not in m2.tools())
finally:
    m2.close()
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
