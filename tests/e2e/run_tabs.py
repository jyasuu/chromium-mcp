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
def tabs(m):
    err, t = m.call("tab_list")
    return [(l[0] == "*", *re.match(r"[* ] (\w+)  (\S+)", l).groups()) for l in t.splitlines() if re.match(r"[* ] \w{8}  ", l)], t
def ref_of(snap, pat): return re.search(pat + r'.*?\[ref=(e\d+)\]', snap).group(1)

m = Mcp(["--enable", "tabs,snapshot,observe,record"], env=CH)
try:
    check("tools listed", {"tab_new", "tab_list", "tab_switch", "tab_close"} <= set(m.tools()))
    m.call("navigate", url=BASE + "/index.html")
    tl, raw = tabs(m); print(raw)
    check("one tab, current, with banner", len(tl) == 1 and tl[0][0] and "untrusted" in raw, raw)
    first = tl[0][1]

    m.call("type_text", selector="#email", text="keep@me.co")
    err, t = m.call("tab_new", url=BASE + "/about.html"); print(t)
    check("tab_new opens and becomes current", not err and "about.html" in t and "now current" in t, t)
    err, url = m.call("get_url"); check("other tools act on the new tab", url.endswith("/about.html"), url)
    tl, raw = tabs(m)
    check("two tabs, new one current", len(tl) == 2 and [c for c, *_ in tl] .count(True) == 1 and next(x for x in tl if x[0])[2].endswith("/about.html"), raw)
    err, t = m.call("get_text", selector="h1"); check("new tab content", "About us" in t, t)

    err, t = m.call("tab_switch", id=first[:5]); check("switch back by id prefix", not err and "index.html" in t, t)
    err, v = m.call("eval_js", script="document.getElementById('email').value")
    check("first tab kept its state (independent pages)", "keep@me.co" in v, v)
    err, url = m.call("get_url"); check("current is the first tab again", url.endswith("/index.html"), url)

    # refs belong to a tab
    err, snap = m.call("snapshot", interactive_only=True)
    r = ref_of(snap, r'button "Next"')
    m.call("tab_switch", id=next(x for x in tabs(m)[0] if not x[0])[1])
    err, t = m.call("click_ref", ref=r); check("refs are reset by a tab switch", err and "snapshot" in t, t)
    m.call("tab_switch", id=first)

    for bad, why in (("zz", "at least 4"), ("dead", "no tab"), ("", "at least 4")):
        err, t = m.call("tab_switch", id=bad); check(f"bad id {bad!r} rejected", err and why in t, t)

    # popups opened by the page
    m.call("navigate", url=BASE + "/popup.html")
    n_before = len(tabs(m)[0])
    m.call("click", selector="#open"); time.sleep(0.8)
    tl, raw = tabs(m); print(raw)
    check("window.open popup shows up in tab_list", len(tl) == n_before + 1, raw)
    pop = next(x for x in tl if "/about.html" in x[2] and not x[0])
    check("opener is still the current tab", next(x for x in tl if x[0])[2].endswith("/popup.html"), raw)
    err, t = m.call("tab_switch", id=pop[1]); check("switch to the popup", not err and "About us" in t or "about.html" in t, t)
    err, t = m.call("get_text", selector="h1"); check("popup content readable", "About us" in t, t)
    # hooks are attached lazily to popups: console works there
    m.call("eval_js", script="console.error('from popup')"); time.sleep(0.3)
    err, t = m.call("console_log"); check("console hook attached to the popup on switch", "from popup" in t, t)

    # close
    err, t = m.call("tab_close"); print(t)
    check("closing the current tab switches to another", not err and "Switched to tab" in t, t)
    err, url = m.call("get_url"); check("and tools still work", not err and url.startswith("http"), url)
    tl, raw = tabs(m)
    other = next((x for x in tl if not x[0]), None)
    if other:
        err, t = m.call("tab_close", id=other[1]); check("closing a non-current tab keeps the current one", not err and "unchanged" in t, t)
    # close everything down to the last tab, then the last one
    while len(tabs(m)[0]) > 1: m.call("tab_close")
    err, t = m.call("tab_close"); check("closing the last tab opens a blank one", not err and "new blank tab" in t, t)
    err, t = m.call("navigate", url=BASE + "/index.html"); check("browser still usable afterwards", not err, t)
    check("exactly one tab remains", len(tabs(m)[0]) == 1, tabs(m)[1])

    # hooks on a tab created by tab_new (network log needs the feature; console is on here)
    m.call("tab_new", url=BASE + "/console.html"); time.sleep(0.4)
    err, t = m.call("console_log"); check("console hook attached to tab_new tabs", "startup failed" in t, t)
    err, t = m.call("wait_for", network_idle=True, timeout_ms=3000); check("network tracking works in the new tab (wait_for network_idle)", not err, t)

    # recording is honest about multiple tabs
    m.call("record_start")
    m.call("tab_new", url=BASE + "/index.html"); m.call("tab_switch", id=tabs(m)[0][0][1])
    err, spec = m.call("export_playwright_test")
    check("recorder notes multi-tab flows", "assumes a single page" in spec, spec)
finally:
    m.close()

# guardrails apply to tab_new
m = Mcp(["--enable", "tabs,guardrails", "--allow-origin", "127.0.0.1", "--max-steps", "3"], env=CH)
try:
    err, t = m.call("tab_new", url="https://example.org/"); check("tab_new obeys the allow-list", err and "allow-origin" in t, t)
    # a refused attempt also costs a step (same as `navigate`): it stops an agent that keeps hitting the wall
    err, t = m.call("tab_new", url=BASE + "/about.html"); check("allowed tab_new works and costs a step", not err and "[steps remaining: 1]" in t, t)
    err, t = m.call("tab_list"); check("tab_list is free", "remaining" not in t, t)
    err, st = m.call("guardrails_status"); check("blocked tab_new recorded", "example.org" in st, st)
finally:
    m.close()

m = Mcp([], env=CH)
try: check("absent by default", not ({"tab_new", "tab_list"} & set(m.tools())) and len(m.tools()) == 12)
finally: m.close()
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
