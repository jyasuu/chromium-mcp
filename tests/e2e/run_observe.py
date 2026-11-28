import os, re, sys, time
sys.path.insert(0, os.path.dirname(__file__))
from server import start
from mcp_client import Mcp
BASE = "http://127.0.0.1:8123"; start(8123)
CH = {"CHROME_PATH": os.environ["CHROME_PATH"]}
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail[:700]}"))
    if not cond: fails.append(name)
def timed(m, tool, **a):
    t = time.time(); r = m.call(tool, **a); return r[0], r[1], int((time.time() - t) * 1000)

m = Mcp(["--enable", "observe,snapshot"], env=CH)
try:
    check("tools listed", {"wait_for", "console_log"} <= set(m.tools()))
    check("network_log NOT exposed by observe alone", "network_log" not in m.tools())

    # ---------------- wait_for
    m.call("navigate", url=BASE + "/dynamic.html")
    err, t, ms = timed(m, "wait_for", text="Data ready"); print(t, ms)
    check("waits for delayed text", not err and "Data ready" in t and 500 <= ms <= 4000, f"{t} {ms}")
    err, t, ms = timed(m, "wait_for", text="Data ready"); check("already true -> returns immediately", not err and ms < 1500, f"{t} {ms}")
    err, t, ms = timed(m, "wait_for", text_gone="temporary banner"); check("waits for text to go", not err, t)
    err, t, ms = timed(m, "wait_for", selector="#temp", state="detached"); check("detached state", not err, t)
    m.call("navigate", url=BASE + "/dynamic.html")
    err, t, ms = timed(m, "wait_for", selector="#late"); check("waits for element to become visible", not err and "late" in t, t)
    err, t, ms = timed(m, "wait_for", selector="#late", state="hidden", timeout_ms=600)
    check("timeout reports the unmet condition", err and "timed out" in t and "#late" in t and "hidden" in t, t)
    err, t, ms = timed(m, "wait_for", text="never appears", timeout_ms=700)
    check("timeout is respected and fast", err and 600 <= ms <= 2500 and "never appears" in t, f"{t} {ms}")
    err, t, ms = timed(m, "wait_for", text="Data ready", selector="#nope", timeout_ms=500)
    check("all conditions must hold (AND)", err and "#nope" in t and "Data ready" not in t.split("not met:")[1], t)

    m.call("navigate", url=BASE + "/dynamic.html")
    m.call("wait_for", text="Data ready")
    m.call("click", selector="#go")
    err, t, ms = timed(m, "wait_for", network_idle=True); print(t, ms)
    check("network_idle waits for the slow XHR", not err and ms >= 800, f"{t} {ms}")
    err, st = m.call("get_text", selector="#status"); check("...and the request had finished", "Request done" in st, st)
    err, t, ms = timed(m, "wait_for", network_idle=True)
    check("network_idle on an idle page still takes >= 500 ms (quiet period observed by the call)", not err and 450 <= ms <= 3000, f"{t} {ms}")
    m.call("click", selector="#go")
    time.sleep(0.2)
    err, t, ms = timed(m, "wait_for", network_idle=True, timeout_ms=300)
    check("network_idle timeout names the pending request", err and "pending" in t and "/api/slow" in t, t)
    m.call("wait_for", network_idle=True, timeout_ms=5000)

    m.call("navigate", url=BASE + "/dynamic.html")
    m.call("click", selector="#nav")
    err, t, ms = timed(m, "wait_for", url_contains="about.html"); check("waits for a delayed navigation", not err and "about" in t.lower(), t)
    err, t, ms = timed(m, "wait_for", text="About us", url_contains="about.html", network_idle=True); check("combined conditions", not err, t)
    for bad in ({}, {"state": "visible"}):
        err, t = m.call("wait_for", **bad); check(f"no condition rejected {bad}", err and "at least one" in t, t)
    err, t = m.call("wait_for", selector="body", state="sideways"); check("bad state rejected", err and "state must be" in t, t)

    # ---------------- console_log
    m.call("navigate", url=BASE + "/console.html")
    time.sleep(0.3)
    err, t = m.call("console_log"); print(t)
    check("banner", "untrusted page content" in t)
    check("default: errors and warnings", "startup failed: code 7" in t and "deprecated thing" in t, t)
    check("default hides log/info", "hello log" not in t and "hello info" not in t, t)
    check("repeated warnings collapsed", "deprecated thing" in t and "(x3)" in t, t)
    check("location included", re.search(r"console\.html:\d+:\d+", t) is not None, t)
    err, t = m.call("console_log", level="all"); check("level=all shows log with args joined", "hello log 42" in t and "hello info" in t, t)
    err, t = m.call("console_log", level="log"); check("level=log", "hello log 42" in t and "hello info" in t, t)
    err, t = m.call("console_log", level="error"); check("level=error only", "startup failed" in t and "deprecated" not in t, t)
    err, t = m.call("console_log", level="loud"); check("bad level rejected", err and "unknown level" in t, t)
    err, t = m.call("console_log", contains="startup"); check("contains filter", "startup failed" in t and "deprecated" not in t, t)

    m.call("console_log", since_last_call=True)                     # move the cursor
    err, t = m.call("console_log", since_last_call=True); check("since_last_call empty when quiet", "no matching" in t, t)
    m.call("click", selector="#boom"); time.sleep(0.4)
    err, t = m.call("console_log", since_last_call=True); print(t)
    check("uncaught exception captured", "[exception]" in t and "explode" in t, t)
    m.call("click", selector="#warn")
    m.call("click", selector="#miss"); time.sleep(0.5)
    err, t = m.call("console_log", since_last_call=True); print(t)
    check("console.warn with object arg", "careful" in t, t)
    check("browser-generated 404 entry", "[browser]" in t and "404" in t, t)
    check("only new entries returned", "startup failed" not in t and "explode" not in t, t)
    err, t = m.call("console_log", clear=True)
    err, t = m.call("console_log", level="all"); check("clear empties the log", "no matching" in t, t)
    m.call("navigate", url=BASE + "/console.html"); time.sleep(0.3)
    err, t = m.call("console_log"); check("log works again after clear + new page", "startup failed" in t, t)
finally:
    m.close()

m = Mcp([], env=CH)
try: check("absent by default", not ({"wait_for", "console_log"} & set(m.tools())) and len(m.tools()) == 12)
finally: m.close()
m = Mcp(["--enable", "network,observe"], env=CH)
try:
    m.call("navigate", url=BASE + "/dynamic.html")
    err, t = m.call("network_log"); check("network + observe share one request log", "network_log" in m.tools() and not err, t)
finally: m.close()
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
