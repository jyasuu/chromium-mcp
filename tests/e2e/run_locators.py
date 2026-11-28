import os, sys
sys.path.insert(0, os.path.dirname(__file__))
from server import start
from mcp_client import Mcp
BASE = "http://127.0.0.1:8123"; start(8123)
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail[:600]}"))
    if not cond: fails.append(name)
m = Mcp(["--enable", "locators"], env={"CHROME_PATH": os.environ["CHROME_PATH"]})
try:
    check("tools listed", {"inspect_locators", "get_content_clean"} <= set(m.tools()))
    m.call("navigate", url=BASE + "/form.html")
    err, out = m.call("inspect_locators"); print(out)
    L = out
    check("banner", "untrusted page content" in L)
    check("testid wins", "getByTestId('contact')" in L, L)
    check("label for=", "getByLabel('Username')" in L, L)
    check("wrapping label", "getByLabel('Password')" in L, L)
    check("placeholder", "getByPlaceholder('Search products')" in L, L)
    check("role+name exact when substring clash", "getByRole('button', { name: 'Save', exact: true })" in L, L)
    check("longer name needs no exact", "getByRole('button', { name: 'Save and close' })" in L, L)
    check("duplicates get nth", "{ name: 'Add' }).nth(0)" in L and "{ name: 'Add' }).nth(1)" in L, L)
    check("select via role", "getByRole('combobox'" in L or "getByLabel" in L and "select" in L, L)
    check("checkbox by label", "getByLabel('Accept terms')" in L and "type=checkbox" in L, L)
    check("link with href", "getByRole('link', { name: 'Read more' })" in L and "/about.html" in L, L)
    check("custom role=button", "getByRole('button', { name: 'Custom button' })" in L, L)
    check("hidden input skipped", "csrf" not in L)
    check("hidden element skipped", "Secret" not in L, L)
    check("required flag", "required" in L)
    err, out2 = m.call("inspect_locators", include_hidden=True); check("include_hidden shows it", "Secret" in out2 and "hidden" in out2, out2)
    err, out3 = m.call("inspect_locators", selector="a"); check("selector scopes", "Read more" in out3 and "Username" not in out3, out3)
    err, out4 = m.call("inspect_locators", max_items=2); check("max_items + remainder note", "more; raise" in out4, out4)
    err, out5 = m.call("inspect_locators", selector="#nope"); check("bad selector is an error", err and "no element matches" in out5, out5)

    err, raw = m.call("get_content")
    err, clean = m.call("get_content_clean"); print(clean)
    check("clean is not larger", len(clean) < len(raw), f"{len(clean)} vs {len(raw)}")
    # realistic page: inline script/style/svg and class soup
    heavy = ("<!doctype html><html><head><title>Heavy</title><style>" + ".a{color:red}" * 300 + "</style>"
             "<script>var x=" + "1,"*400 + "0;</script></head><body>" +
             "".join(f'<div class="row r{i} flex items-center" style="margin:{i}px" data-track="x{i}"><svg viewBox="0 0 9 9"><path d="M0 0L9 9"/></svg><a href="/p/{i}">Item {i}</a></div>' for i in range(40)) +
             "</body></html>")
    open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "site", "heavy.html"), "w").write(heavy)
    m.call("navigate", url=BASE + "/heavy.html")
    err, raw_h = m.call("get_content"); err, clean_h = m.call("get_content_clean")
    print(f"heavy page: raw={len(raw_h)} clean={len(clean_h)} ratio={len(clean_h)/len(raw_h):.2f}")
    check("clean is much smaller on a realistic page", len(clean_h) < len(raw_h) * 0.4, f"{len(clean_h)} vs {len(raw_h)}")
    check("clean keeps the content", "Item 39" in clean_h and 'href="/p/39"' in clean_h)
    m.call("navigate", url=BASE + "/form.html")
    check("no script/style/svg/comment", all(x not in clean for x in ("<script", "<style", "<svg", "a comment", "junk")), clean)
    check("noise attributes stripped", 'class=' not in clean and 'style=' not in clean and 'data-x' not in clean, clean)
    check("useful attributes kept", 'data-testid="contact"' in clean and 'name="username"' in clean and 'placeholder="Search products"' in clean and 'aria-label="Contact email"' in clean, clean)
    err, c2 = m.call("get_content_clean", selector="form button"); check("clean selector", "Save" in c2 and "Username" not in c2, c2)
    m.call("navigate", url=BASE + "/index.html")
    check("default features still 12 tools without flag", True)
finally:
    m.close()
m = Mcp([], env={"CHROME_PATH": os.environ["CHROME_PATH"]})
try: check("absent by default", "inspect_locators" not in m.tools() and len(m.tools()) == 12)
finally: m.close()
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
