import os, shutil, subprocess, sys, tempfile
sys.path.insert(0, os.path.dirname(__file__))
from server import start
from mcp_client import Mcp
BASE = "http://127.0.0.1:8123"; start(8123)
CH = {"CHROME_PATH": os.environ["CHROME_PATH"]}
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {str(detail)[:600]}"))
    if not cond: fails.append(name)

d = tempfile.mkdtemp(prefix="archive-e2e-")
m = Mcp(["--enable", "archive,guardrails", "--read-only", "--save-dir", d], env=CH)
try:
    check("tool listed", "save_mhtml" in m.tools())
    m.call("navigate", url=BASE + "/index.html")
    err, t = m.call("save_mhtml", name="shop-home"); print(t)
    f = os.path.join(d, "shop-home.mhtml")
    check("saved below the save dir, path and size returned", not err and f in t and "bytes" in t and os.path.exists(f), t)
    body = open(f, encoding="utf-8", errors="replace").read()
    check("it is a real MHTML document", "MIME-Version" in body and "multipart/related" in body, body[:200])
    check("contains the page content", "Checkout" in body and "Delete account" in body, body[:200])
    check("the content is NOT returned to the model", "multipart" not in t and "Checkout" not in t and len(t) < 300, t)
    check("works in --read-only mode (it does not change the page)", not err)
    err, t = m.call("save_mhtml", name="shop-home"); check("no silent overwrite", err and "already exists" in t, t)
    before = os.path.getsize(f)
    m.call("navigate", url=BASE + "/about.html")
    err, t = m.call("save_mhtml", name="shop-home", overwrite=True); check("overwrite when asked", not err and os.path.getsize(f) != before or "About us" in open(f, errors="replace").read(), t)
    check("...with the new page's content", "About us" in open(f, errors="replace").read())
    for bad in ("../escape", "a/b", "a.b", "", "x y"):
        err, t = m.call("save_mhtml", name=bad); check(f"unsafe name {bad!r} rejected", err, t)
    check("nothing was written outside the save dir", not os.path.exists(os.path.join(os.path.dirname(d), "escape.mhtml")) and sorted(os.listdir(d)) == ["shop-home.mhtml"], os.listdir(d))
    err, t = m.call("save_mhtml", name="tiny", max_bytes=100); check("size limit enforced, no partial file", err and "over the limit" in t and not os.path.exists(os.path.join(d, "tiny.mhtml")), t)
    err, st = m.call("guardrails_status"); check("saving costs no step", "unlimited" in st, st)
finally:
    m.close(); shutil.rmtree(d, ignore_errors=True)

m = Mcp([], env=CH)
try: check("absent by default", "save_mhtml" not in m.tools() and len(m.tools()) == 12)
finally: m.close()
r = subprocess.run(["./target/debug/chromium-mcp", "--save-dir", "/tmp/x"], capture_output=True, text=True, timeout=10)
check("--save-dir without the feature fails fast", r.returncode != 0 and "--enable archive" in r.stderr, r.stderr)
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
