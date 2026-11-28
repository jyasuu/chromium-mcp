import json, os, re, shutil, sys, tempfile
sys.path.insert(0, os.path.dirname(__file__))
from server import start
from mcp_client import Mcp
BASE = "http://127.0.0.1:8123"; start(8123)
CH = {"CHROME_PATH": os.environ["CHROME_PATH"]}
SITE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "site")
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail[:700]}"))
    if not cond: fails.append(name)

V1 = '<!doctype html><html><head><title>Drift</title></head><body><main><h1>Settings</h1><label for="a">Alpha</label><input id="a" name="alpha"><button type="button">Save</button></main></body></html>'
V2 = '<!doctype html><html><head><title>Drift</title></head><body><main><h1>Settings</h1><label for="b">Beta</label><input id="b" name="beta"><button type="button">Save</button><button type="button">Reset</button></main></body></html>'
drift_file = os.path.join(SITE, "drift.html")
d = tempfile.mkdtemp(prefix="uimap-e2e-")
m = Mcp(["--enable", "uimap", "--uimap-dir", d], env=CH)
try:
    check("tools listed", {"uimap_save", "uimap_get"} <= set(m.tools()))
    err, t = m.call("uimap_get"); check("empty list", not err and "no ui-maps" in t, t)

    open(drift_file, "w").write(V1)
    err, t = m.call("navigate", url=BASE + "/drift.html"); check("navigate: no hint without maps", "ui-map" not in t, t)
    err, t = m.call("uimap_save", name="settings", notes="Needs an admin session.\nTable loads lazily."); print(t)
    check("save ok", not err and "Saved ui-map `settings` (2 controls" in t, t)
    check("files written", os.path.exists(os.path.join(d, "settings.json")) and os.path.exists(os.path.join(d, "settings.md")), str(os.listdir(d)))
    md = open(os.path.join(d, "settings.md")).read()
    check("markdown has notes + locators", "Needs an admin session." in md and "getByLabel('Alpha')" in md and "getByRole('button', { name: 'Save' })" in md, md)
    err, t = m.call("uimap_save", name="../evil"); check("path traversal rejected", err and "letters" in t, t)
    check("nothing written outside", not os.path.exists(os.path.join(os.path.dirname(d), "evil.json")))
    err, t = m.call("uimap_save", name="bad name"); check("spaces rejected", err, t)

    err, t = m.call("uimap_get"); check("list shows map", "settings" in t and "2 controls" in t, t)
    err, t = m.call("uimap_get", name="settings"); check("get: no drift on same page", "no drift" in t and "Needs an admin session" in t, t)
    err, t = m.call("uimap_get", name="nope"); check("unknown map rejected", err and "no ui-map" in t, t)

    # a navigate to the same page mentions the map
    err, t = m.call("navigate", url=BASE + "/drift.html"); print(t)
    check("navigate hint: map exists, page matches", "ui-map `settings`" in t and "page matches it" in t, t)

    # the page changes on the server: Alpha input removed, Beta + Reset added
    open(drift_file, "w").write(V2)
    err, t = m.call("navigate", url=BASE + "/drift.html"); print(t)
    err, body = m.call("get_text", selector="body")
    check("(precondition) the browser really shows the new page", "Reset" in body, body)
    check("navigate warns about drift", "DRIFT" in t and "1 removed" in t and "2 control(s) added" in t, t)
    err, t = m.call("uimap_get", name="settings"); print(t.split("## Check")[1])
    check("uimap_get details the drift", "- getByLabel('Alpha')" in t and "+ getByLabel('Beta')" in t and "+ getByRole('button', { name: 'Reset' })" in t, t)

    # re-saving refreshes the map; drift disappears
    m.call("uimap_save", name="settings")
    err, t = m.call("uimap_get", name="settings"); check("resave clears drift", "no drift" in t, t)

    # different page than the map describes
    m.call("navigate", url=BASE + "/index.html")
    err, t = m.call("uimap_get", name="settings"); check("other page: not checked", "not checked" in t, t)
    err, t = m.call("uimap_get", name="settings", check=False); check("check=false skips comparison", "Check against" not in t, t)
    err, t = m.call("navigate", url=BASE + "/about.html"); check("no hint on unrelated page", "ui-map" not in t, t)

    # id-like URL segments share a template
    m.call("navigate", url=BASE + "/shop/product/1")
    m.call("uimap_save", name="product", notes="any product id")
    err, t = m.call("navigate", url=BASE + "/shop/product/77"); check("map applies to other ids of the same template", "ui-map `product`" in t and "page matches it" in t, t)
finally:
    m.close(); shutil.rmtree(d, ignore_errors=True)
    if os.path.exists(drift_file): os.remove(drift_file)

# persistence across server restarts
d = tempfile.mkdtemp(prefix="uimap-e2e-")
try:
    m = Mcp(["--enable", "uimap", "--uimap-dir", d], env=CH)
    m.call("navigate", url=BASE + "/form.html"); m.call("uimap_save", name="persist"); m.close()
    m = Mcp(["--enable", "uimap", "--uimap-dir", d], env=CH)
    err, t = m.call("uimap_get"); check("maps survive a restart", "persist" in t, t)
    err, t = m.call("navigate", url=BASE + "/form.html"); check("hint after restart", "ui-map `persist`" in t, t)
    m.close()
finally:
    shutil.rmtree(d, ignore_errors=True)

m = Mcp([], env=CH)
try: check("absent by default", "uimap_save" not in m.tools() and len(m.tools()) == 12)
finally: m.close()
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
