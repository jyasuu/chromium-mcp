import json, os, re, sys
sys.path.insert(0, os.path.dirname(__file__))
from server import start
from mcp_client import Mcp

BASE = "http://127.0.0.1:8123"
start(8123)
m = Mcp(["--enable", "snapshot"], env={"CHROME_PATH": os.environ["CHROME_PATH"]})
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail[:400]}"))
    if not cond: fails.append(name)

try:
    err, t = m.call("navigate", url=BASE + "/index.html"); check("navigate", not err, t)
    err, snap = m.call("snapshot"); check("snapshot ok", not err, snap)
    print("-----\n" + snap + "\n-----")
    check("banner", "untrusted page content" in snap)
    check("heading", 'heading "Checkout" [level=1]' in snap, snap)
    ref = lambda pat: (re.search(pat + r'.*?\[ref=(e\d+)\]', snap) or [None, None])[1]
    email, nxt, agree, delete = ref(r'textbox "Email"'), ref(r'button "Next"'), ref(r'checkbox'), ref(r'button "Delete account"')
    check("refs found", all([email, nxt, agree, delete]), snap)

    full_len, html_len = len(snap), len(m.call("get_content")[1])
    print(f"snapshot chars={full_len}  get_content chars={html_len}")

    err, t = m.call("type_ref", ref=email, text="a@b.co"); check("type_ref", not err, t)
    err, v = m.call("eval_js", script="document.getElementById('email').value"); check("typed value", "a@b.co" in v, v)
    err, t = m.call("type_ref", ref=email, text="x@y.zz"); 
    err, v = m.call("eval_js", script="document.getElementById('email').value"); check("clear replaces", json.loads(v) == "x@y.zz", v)
    err, t = m.call("type_ref", ref=email, text="!", clear=False)
    err, v = m.call("eval_js", script="document.getElementById('email').value"); check("append", json.loads(v) == "x@y.zz!", v)
    m.call("type_ref", ref=email, text="a@b.co")

    pay = ref(r'combobox "Payment"')
    err, t = m.call("select_ref", ref=pay, value="Cash"); check("select_ref", not err, t)
    err, v = m.call("eval_js", script="document.getElementById('pay').value"); check("select changed", json.loads(v) == "Cash", v)
    err, t = m.call("select_ref", ref=pay, value="Nope"); check("select mismatch lists options", err and "Cash" in t, t)
    check("no duplicate label text", 'text "Email"' not in snap and 'text "Payment"' not in snap, snap)
    check("textbox value text not repeated", snap.count("a@b.co") == 0, snap)

    err, t = m.call("click_ref", ref=agree); check("click checkbox", not err, t)
    err, v = m.call("eval_js", script="document.getElementById('agree').checked"); check("checkbox checked", v.strip() == "true", v)

    err, t = m.call("click_ref", ref=nxt); check("click next", not err, t)
    import time; time.sleep(0.5)
    err, v = m.call("get_text", selector="#result"); check("fetch result shown", "Saved for a@b.co" in v, v)

    # diff
    err, d = m.call("snapshot", diff=True); print(d)
    check("diff mode", "mode: diff" in d and "Saved for a@b.co" in d and "Checkout" not in d.split("lines:")[1] if "mode: diff" in d else False, d)
    err, d2 = m.call("snapshot", diff=True); check("diff no change", "no changes" in d2, d2)

    # selector scope
    err, sc = m.call("snapshot", selector="form"); print(sc)
    check("scope excludes nav", "About us" not in sc and "Email" in sc, sc)
    err, io = m.call("snapshot", interactive_only=True); check("interactive_only", "heading" not in io and "[ref=" in io, io)

    # stale refs after navigation
    m.call("navigate", url=BASE + "/about.html")
    err, t = m.call("click_ref", ref=nxt); check("stale ref rejected", err and "snapshot" in t, t)
    err, s2 = m.call("snapshot"); check("new page snapshot", 'heading "About us"' in s2, s2)

    # nav triggered by click_ref changes url
    m.call("navigate", url=BASE + "/index.html")
    err, s3 = m.call("snapshot", interactive_only=True)
    about = (re.search(r'link "About us".*?\[ref=(e\d+)\]', s3) or [None, None])[1]
    err, t = m.call("click_ref", ref=about); check("click link waits for navigation", not err and "about.html" in t and "navigated" in t, t)
    err, s4 = m.call("snapshot"); check("snapshot after click nav", 'heading "About us"' in s4, s4)

    # budget
    err, small = m.call("snapshot", max_chars=100); check("max_chars truncates", "truncated" in small, small)
finally:
    m.close()
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
