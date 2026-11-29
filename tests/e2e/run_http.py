"""HTTP transport: shared-browser default and --isolate-sessions."""
import glob, os, signal, socket, subprocess, sys, threading, time
sys.path.insert(0, os.path.dirname(__file__))
from server import start
from mcp_http_client import McpHttp

B = "http://127.0.0.1:8123"; start(8123)
CHROME = os.environ["CHROME_PATH"]
PORT = 8788
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {str(detail)[:600]}"))
    if not cond: fails.append(name)

def launch(*args):
    p = subprocess.Popen(["./target/debug/chromium-mcp", "--transport", "http", "--addr", f"127.0.0.1:{PORT}", *args],
                         env={**os.environ, "CHROME_PATH": CHROME}, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try: socket.create_connection(("127.0.0.1", PORT), timeout=0.2).close(); return p
        except OSError: time.sleep(0.1)
    p.kill(); raise RuntimeError("server did not start")

def stop(p):
    p.send_signal(signal.SIGINT)
    try: p.wait(timeout=15)
    except subprocess.TimeoutExpired: p.kill()

def chrome_procs(pid):
    r = subprocess.run(["pgrep", "-f", f"chromium-mcp-profile-{pid}-"], capture_output=True, text=True)
    return len(r.stdout.split())
def profile_dirs(pid): return len(glob.glob(f"/tmp/chromium-mcp-profile-{pid}-*"))

# =========================== shared (default) ===========================
p = launch("--enable", "snapshot,guardrails,explore,record,observe", "--max-steps", "40")
try:
    a, b = McpHttp(), McpHttp()
    check("two sessions get distinct session ids", a.sid and b.sid and a.sid != b.sid)
    check("same tool list in both", a.tools() == b.tools() and "snapshot" in a.tools())
    a.call("navigate", url=B + "/index.html")
    err, u = b.call("get_url"); check("[shared] session B sees A's page", u.endswith("/index.html"), u)
    err, snap = a.call("snapshot", interactive_only=True)
    import re
    ref = re.search(r'textbox "Email".*?\[ref=(e\d+)\]', snap).group(1)
    err, t = b.call("type_ref", ref=ref, text="shared@x.co"); check("[shared] B can use A's snapshot refs", not err, t)
    err, v = a.call("eval_js", script="document.getElementById('email').value"); check("[shared] ...and A sees the result", "shared@x.co" in v, v)
    err, st = b.call("guardrails_status"); used_b = st
    check("[shared] one step budget for all sessions", "remaining of 40" in st and not "40 remaining" in st, st)

    # a long explore in A must not block B or disturb the shared tab
    res = {}
    def run_explore():
        res["t0"] = time.time(); res["out"] = a.call("explore", start_url=B + "/shop/index.html", max_pages=6); res["dt"] = time.time() - res["t0"]
    th = threading.Thread(target=run_explore); th.start()
    time.sleep(0.5)
    lat = []
    for _ in range(4):
        t0 = time.time(); err, u = b.call("get_url"); lat.append(time.time() - t0)
    th.join()
    check("[shared] explore finished", not res["out"][0] and "shop/index.html" in res["out"][1], res["out"])
    check("[shared] B stays responsive during A's explore", max(lat) < 3.0 and not err, lat)
    check("[shared] explore did not move the shared tab", u.endswith("/index.html"), u)

    # parallel calls from both sessions
    results = {}
    def worker(i, s):
        err, v = s.call("eval_js", script=f"{i} * 7"); results[i] = (err, v.strip().splitlines()[0])
    ths = [threading.Thread(target=worker, args=(i, a if i % 2 else b)) for i in range(12)]
    [t.start() for t in ths]; [t.join() for t in ths]
    check("[shared] 12 parallel calls across 2 sessions all correct", all(results[i] == (False, str(i * 7)) for i in range(12)), results)

    # recorder is shared too
    a.call("record_start", title="shared rec")
    b.call("navigate", url=B + "/about.html")
    err, spec = a.call("export_playwright_test"); check("[shared] A's recording contains B's navigation", "about.html" in spec, spec)
    a.call("record_stop")

    # one session closing the browser: the other just relaunches
    a.call("close_browser")
    err, t = b.call("navigate", url=B + "/index.html"); check("[shared] B recovers after A closed the browser", not err, t)
    a.close()
    err, u = b.call("get_url"); check("[shared] ending session A does not affect B", not err and u.endswith("/index.html"), u)
    b.close()
finally:
    stop(p)
check("[shared] server shutdown leaves no Chrome behind", chrome_procs(p.pid) == 0, chrome_procs(p.pid))
check("[shared] ...and no profile directory", profile_dirs(p.pid) == 0, profile_dirs(p.pid))

# ============================ isolated ===================================
p = launch("--enable", "snapshot,guardrails,record,network,observe", "--isolate-sessions", "--max-sessions", "4",
           "--session-idle-secs", "4", "--max-steps", "12")
try:
    a, b = McpHttp(), McpHttp()
    err, u = a.call("get_url"); check("[isolated] a new session starts on a blank page", u == "about:blank", u)
    a.call("navigate", url=B + "/index.html")
    err, u = b.call("get_url"); check("[isolated] B does NOT see A's page", u == "about:blank", u)
    b.call("navigate", url=B + "/about.html")
    err, u = a.call("get_url"); check("[isolated] A unaffected by B's navigation", u.endswith("/index.html"), u)

    a.call("eval_js", script="document.cookie = 'k=secret; path=/'")
    b.call("navigate", url=B + "/index.html")
    err, c = b.call("eval_js", script="document.cookie"); check("[isolated] cookies do not leak between sessions", "secret" not in c, c)
    err, c = a.call("eval_js", script="document.cookie"); check("[isolated] ...but A keeps its own", "secret" in c, c)

    err, snap = a.call("snapshot", interactive_only=True)
    ref = re.search(r'button "Next".*?\[ref=(e\d+)\]', snap).group(1)
    err, t = b.call("click_ref", ref=ref); check("[isolated] A's refs are unknown to B", err and "snapshot" in t, t)

    # network log / recorder are per session
    err, nl = b.call("network_log", resource_types=["all"]); check("[isolated] B's request log lacks A's requests", "about.html" in nl and nl.count("index.html") == 1, nl)
    a.call("record_start", title="only A"); a.call("navigate", url=B + "/danger.html")
    b.call("record_start", title="only B")
    err, sa = a.call("export_playwright_test"); err, sb = b.call("export_playwright_test")
    check("[isolated] recordings are separate", "danger.html" in sa and "danger.html" not in sb and "only B" in sb, sa + sb)

    # budgets are per session (max-steps 12)
    a.call("eval_js", script="1"); a.call("eval_js", script="1")          # A spends two more steps than B
    err, st = a.call("guardrails_status"); err2, stb = b.call("guardrails_status")
    ra = int(re.search(r"(\d+) remaining of 12", st).group(1)); rb = int(re.search(r"(\d+) remaining of 12", stb).group(1))
    print("remaining A:", ra, "B:", rb)
    check("[isolated] each session counts only its own steps (A spent 2 more)", rb - ra == 2 and ra < 12, (ra, rb))
    for _ in range(15): a.call("eval_js", script="1")
    err, t = a.call("eval_js", script="1"); check("[isolated] A exhausts its budget", err and "budget exhausted" in t, t)
    err, t = b.call("eval_js", script="1"); check("[isolated] ...while B still has its own budget", not err and "steps remaining" in t, t)
    # pending approval does not cross sessions
    a.call("guardrails_confirm", note="x")

    # more sessions than the cap are refused; a closed session frees its slot
    c, d = McpHttp(), McpHttp()
    refused = False
    try: McpHttp()
    except Exception as e: refused = True; msg = str(e)
    check("[isolated] the 5th concurrent session is refused (cap 4)", refused, "no error")
    c.close(); d.close(); a.close()
    ok = False
    for _ in range(40):
        try: e = McpHttp(); ok = True; break
        except Exception: time.sleep(0.25)
    check("[isolated] ending sessions frees slots", ok)
    if ok: e.close()

    # concurrent session creation: unique profile dirs, no collisions
    sessions, errs = [], []
    def mk():
        try:
            s = McpHttp(); r = s.call("navigate", url=B + "/about.html"); sessions.append((s, r))
        except Exception as ex: errs.append(str(ex))
    for s_ in list(sessions): pass
    b.close()
    ths = [threading.Thread(target=mk) for _ in range(4)]
    [t.start() for t in ths]; [t.join() for t in ths]
    check("[isolated] 4 sessions started at once all get a working browser", len(sessions) == 4 and all(not r[0] for _, r in sessions), (errs, [r for _, r in sessions]))
    check("[isolated] one Chrome process tree per session", chrome_procs(p.pid) >= 4, chrome_procs(p.pid))
    dirs = glob.glob(f"/tmp/chromium-mcp-profile-{p.pid}-*"); check("[isolated] distinct profile dirs", len(dirs) >= 4 and len(set(dirs)) == len(dirs), dirs)

    # the idle reaper (4 s): a session that is only *waiting* must not be reaped
    s = sessions[0][0]
    s.call("navigate", url=B + "/dynamic.html")
    s.call("eval_js", script="(() => { fetch('/api/slow?ms=9000'); return 1 })()")   # fire and forget
    time.sleep(0.5)
    err, t = s.call("wait_for", network_idle=True, timeout_ms=7000)
    check("[isolated] a long wait_for is not interrupted by the idle reaper", err and "timed out" in t and "pending" in t, t)
    err, u = s.call("get_url"); check("[isolated] ...and its page is still there", u.endswith("/dynamic.html"), u)

    # a long call that FINISHES must not be reaped the moment it ends (idle is measured from its end)
    s2 = sessions[2][0]
    s2.call("navigate", url=B + "/about.html")
    err, t = s2.call("eval_js", script="new Promise(r => setTimeout(() => r('slept'), 6000))")
    err2, u = s2.call("get_url")
    check("[isolated] a 6 s call (idle limit 4 s) is not reaped right after it ends", "slept" in t and u.endswith("/about.html"), (t, u))

    # genuinely idle sessions are closed, and restart on demand
    time.sleep(11)
    check("[isolated] idle sessions' Chrome processes were reaped", chrome_procs(p.pid) == 0, chrome_procs(p.pid))
    err, u = sessions[1][0].call("get_url"); check("[isolated] an idle session transparently restarts (state reset)", not err and u == "about:blank", u)
    err, t = sessions[1][0].call("navigate", url=B + "/index.html"); check("[isolated] ...and is usable again", not err, t)
    for s_, _ in sessions: s_.close()
finally:
    stop(p)
check("[isolated] shutdown leaves no Chrome behind", chrome_procs(p.pid) == 0, chrome_procs(p.pid))
check("[isolated] ...and no profile directories", profile_dirs(p.pid) == 0, glob.glob(f"/tmp/chromium-mcp-profile-{p.pid}-*"))

# ============================ flag validation ============================
for args, want in ((["--isolate-sessions"], "transport http"), (["--transport", "http", "--max-sessions", "3"], "--isolate-sessions"),
                   (["--transport", "http", "--session-idle-secs", "5"], "--isolate-sessions")):
    r = subprocess.run(["./target/debug/chromium-mcp", *args], capture_output=True, text=True, timeout=10, env={**os.environ, "CHROME_PATH": CHROME})
    check(f"flags {args} are rejected", r.returncode != 0 and want in r.stderr, r.stderr)
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
