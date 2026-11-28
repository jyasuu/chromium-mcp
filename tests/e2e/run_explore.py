import os, re, shutil, sys, tempfile
sys.path.insert(0, os.path.dirname(__file__))
import server
from server import start, HITS
from mcp_client import Mcp
BASE = "http://127.0.0.1:8123"; start(8123)
CH = {"CHROME_PATH": os.environ["CHROME_PATH"]}
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail[:700]}"))
    if not cond: fails.append(name)
hits_since = lambda n: HITS[n:]

m = Mcp(["--enable", "explore"], env=CH)
try:
    check("tools listed", {"explore", "explore_get"} <= set(m.tools()))
    err, t = m.call("explore_get"); check("explore_get before explore rejected", err and "explore" in t, t)

    m.call("navigate", url=BASE + "/form.html")                  # shared tab elsewhere
    n0 = len(HITS)
    err, idx = m.call("explore", start_url=BASE + "/shop/index.html"); print(idx)
    h = [x for x in hits_since(n0)]
    pages = re.findall(r'^#(\d+) d(\d) (\S+)', idx, re.M)
    urls = [p[2] for p in pages]
    check("starts at the start url", urls and urls[0].endswith("/shop/index.html"), idx)
    check("untrusted banner", "untrusted page content" in idx)
    check("one product per template", sum("/shop/product/" in u for u in urls) == 1, idx)
    check("category and search visited", any("category.html" in u for u in urls) and any("search.html" in u for u in urls), idx)
    check("same-template pages skipped (counted)", re.search(r"(\d+) same-template", idx) and int(re.search(r"(\d+) same-template", idx).group(1)) >= 2, idx)
    check("logout/delete never requested", not any("logout" in x or "delete" in x for x in h), str(h))
    check("risky urls counted as excluded", re.search(r"(\d+) excluded/risky", idx) and int(re.search(r"(\d+) excluded/risky", idx).group(1)) >= 2, idx)
    check("offsite link counted, never requested", re.search(r"(\d+) offsite", idx) and int(re.search(r"(\d+) offsite", idx).group(1)) >= 1, idx)
    check("product 2 and 3 not requested", not any(x.startswith("/shop/product/2") or x.startswith("/shop/product/3") for x in h), str(h))
    check("buttons were never clicked", "CLICKED" not in idx)
    err, url = m.call("get_url"); check("shared tab undisturbed", url.endswith("/form.html"), url)
    err, title = m.call("eval_js", script="document.title"); check("shared tab content intact", "Locators" in title, title)

    err, p1 = m.call("explore_get", page=1); print(p1)
    check("page detail has controls with locators", "getByRole('button', { name: 'Buy now' })" in p1, p1)
    check("page detail records API call made on load", "GET /api/products 200" in p1, p1)
    err, idx2 = m.call("explore_get"); check("explore_get index", idx2 == idx, idx2)
    sp = next(int(a) for a, b, u in pages if "search.html" in u)
    err, ps = m.call("explore_get", page=sp); check("form fields recorded", "GET /shop/search.html" in ps and "q:text*" in ps and "getByLabel('Query')" in ps, ps)
    err, t = m.call("explore_get", page=99); check("bad page number rejected", err and "no page #99" in t, t)

    err, small = m.call("explore", start_url=BASE + "/shop/index.html", max_pages=2)
    check("max_pages respected", len(re.findall(r'^#\d+ d', small, re.M)) == 2 and "over page limit" in small, small)
    err, shallow = m.call("explore", start_url=BASE + "/shop/index.html", max_depth=1)
    check("max_depth=1 stops at depth 1", not any(f" d{d} " in shallow for d in (2, 3)) and "deep" not in shallow.split("skipped")[0], shallow)
    err, deep = m.call("explore", start_url=BASE + "/shop/index.html", max_depth=3, max_pages=20)
    check("deeper crawl reaches the chain", "/shop/deep/a.html" in deep and "/shop/deep/b.html" in deep, deep)
    err, inc = m.call("explore", start_url=BASE + "/shop/index.html", include=["*/search*"])
    check("include limits the crawl", all(("search" in u or u.endswith("index.html")) for u in re.findall(r'^#\d+ d\d (\S+)', inc, re.M)) and "category" not in inc.split("skipped")[0], inc)
    err, ex = m.call("explore", start_url=BASE + "/shop/index.html", exclude=["*category*"], per_template=3)
    check("exclude honoured; per_template=3 visits more products", "category" not in ex.split("skipped")[0] and ex.count("/shop/product/") == 3, ex)
    m.call("navigate", url=BASE + "/shop/index.html")
    err, cur = m.call("explore", max_pages=1); check("default start = current page", "/shop/index.html" in cur, cur)
    err, bad = m.call("explore", start_url="not a url"); check("bad start url is an error", err, bad)
    err, bad = m.call("navigate", url="about:blank"); err, bad = m.call("explore"); check("no usable start without start_url", err and "start" in bad.lower(), bad)
finally:
    m.close()

# written to disk
d = tempfile.mkdtemp(prefix="explore-e2e-")
m = Mcp(["--enable", "explore", "--explore-dir", d], env=CH)
try:
    err, o = m.call("explore", start_url=BASE + "/shop/index.html", max_pages=3)
    files = sorted(os.listdir(os.path.join(d, "pages"))) if os.path.isdir(os.path.join(d, "pages")) else []
    check("explore-dir written", "Saved to" in o and os.path.exists(os.path.join(d, "index.md")) and os.path.exists(os.path.join(d, "sitemap.json")) and len(files) == 3, f"{o} {files}")
    check("page file names are slugs", files and files[0].startswith("01-"), str(files))
finally:
    m.close(); shutil.rmtree(d, ignore_errors=True)

# guardrails apply to the crawl
m = Mcp(["--enable", "explore,guardrails", "--deny-url-pattern", "*category*", "--allow-origin", "127.0.0.1", "--read-only", "--max-steps", "3"], env=CH)
try:
    n0 = len(HITS)
    err, g = m.call("explore", start_url=BASE + "/shop/index.html"); print(g)
    check("explore works in read-only mode", not err and "/shop/index.html" in g, g)
    check("deny pattern blocks pages (counted) and they are never requested", "blocked by guardrails" in g and not any("category" in x for x in HITS[n0:]), g + str(HITS[n0:]))
    check("explore costs one step", "[steps remaining: 2]" in g, g)
    err, o = m.call("explore", start_url="https://example.org/"); check("start outside allow-list rejected", err and "allow-origin" in o, o)
finally:
    m.close()

m = Mcp([], env=CH)
try: check("absent by default", "explore" not in m.tools() and len(m.tools()) == 12)
finally: m.close()
import subprocess
for flag in ("--explore-dir", "--uimap-dir"):
    p = subprocess.run(["./target/debug/chromium-mcp", flag, "/tmp/x"], capture_output=True, text=True, timeout=10)
    check(f"{flag} without the feature fails fast", p.returncode != 0 and "--enable" in p.stderr, p.stderr)
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
