"""Record a flow with the MCP server, export it, then RUN the exported spec with
real Playwright (needs PLAYWRIGHT_DIR with @playwright/test installed and a
playwright.config.js pointing at CHROME_PATH; skipped if absent)."""
import os, re, subprocess, sys
sys.path.insert(0, os.path.dirname(__file__))
from server import start
from mcp_client import Mcp

BASE = "http://127.0.0.1:8123"; start(8123)
PW = os.environ.get("PLAYWRIGHT_DIR")
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail[:700]}"))
    if not cond: fails.append(name)
def ref_of(snap, pat): return re.search(pat + r'.*?\[ref=(e\d+)\]', snap).group(1)

m = Mcp(["--enable", "snapshot,record"], env={"CHROME_PATH": os.environ["CHROME_PATH"]})
try:
    check("record tools listed", {"record_start", "record_stop", "record_assert", "export_playwright_test"} <= set(m.tools()))
    err, t = m.call("record_assert", text="x"); check("assert before start rejected", err and "not recording" in t, t)

    m.call("navigate", url=BASE + "/index.html")          # page already open
    err, t = m.call("record_start", title="checkout flow"); check("start with open page", "initial page" in t, t)
    err, snap = m.call("snapshot", interactive_only=True)
    m.call("type_ref", ref=ref_of(snap, r'textbox "Email"'), text="wrong@x.co")
    m.call("type_ref", ref=ref_of(snap, r'textbox "Email"'), text="a@b.co")          # replaces: only last kept
    m.call("select_ref", ref=ref_of(snap, r'combobox "Payment"'), value="Cash")
    m.call("click_ref", ref=ref_of(snap, r'checkbox "I agree"'))
    m.call("click_ref", ref=ref_of(snap, r'button "Next"'))
    import time; time.sleep(0.6)
    err, t = m.call("record_assert", text="Saved for a@b.co"); check("assert text ok", not err, t)
    err, t = m.call("record_assert", text="THIS IS NOT ON THE PAGE"); check("false text assertion rejected", err and "not found" in t, t)
    err, t = m.call("record_assert", url_contains="nowhere"); check("false url assertion rejected", err, t)
    err, t = m.call("record_assert", url_contains="index.html"); check("url assertion ok", not err, t)
    err, t = m.call("record_assert"); check("empty assert rejected", err, t)

    # CSS-based actions on another page
    m.call("navigate", url=BASE + "/form.html")
    m.call("type_text", selector="#u", text="bob")
    m.call("type_text", selector="input[name=password]", text="s3cret", press_key_after="Tab")
    m.call("click", selector="form button:nth-of-type(4)")     # the 2nd "Add" button
    m.call("click", selector="[role=button]")                    # a div, not a native control
    m.call("click", selector="a[href='/about.html']")
    time.sleep(0.5)
    err, t = m.call("record_assert", text="About us"); check("assert after link nav", not err, t)
    err, t = m.call("record_stop"); check("stop", "step(s)" in t, t); print(t)
    # actions after stop are not recorded
    m.call("navigate", url=BASE + "/index.html")
    err, spec = m.call("export_playwright_test"); print(spec)

    check("title used", "test('checkout flow'" in spec, spec)
    check("initial goto from open page", "await page.goto('http://127.0.0.1:8123/index.html');" in spec, spec)
    # the email input has a data-testid, which outranks its label
    check("fill uses testid locator, last value only", "getByTestId('email-input').fill('a@b.co')" in spec and "wrong@x.co" not in spec, spec)
    check("select recorded", ".selectOption('Cash')" in spec, spec)
    check("checkbox click by label", "getByLabel('I agree').click()" in spec, spec)
    check("button click by role", "getByRole('button', { name: 'Next' }).click()" in spec, spec)
    check("assertions recorded", "getByText('Saved for a@b.co')" in spec and "toHaveURL" in spec and "THIS IS NOT" not in spec, spec)
    check("css type_text -> label locator", "getByLabel('Username').fill('bob')" in spec, spec)
    check("press_key_after recorded", ".press('Tab')" in spec, spec)
    check("duplicate button gets nth(1)", "getByRole('button', { name: 'Add' }).nth(1).click()" in spec, spec)
    check("div role=button handled", "getByRole('button', { name: 'Custom button' }).click()" in spec, spec)
    check("link click", "getByRole('link', { name: 'Read more' }).click()" in spec, spec)
    check("nothing recorded after stop", spec.count("page.goto") == 2, spec)

    # restart discards; name override; empty export valid
    m.call("record_start"); err, e = m.call("export_playwright_test", name="empty one")
    check("restart discards + name override", "test('empty one'" in e and "no steps" in e or "page.goto" in e, e)
    m.call("record_stop")

    # type_ref append mode
    m.call("navigate", url=BASE + "/index.html")
    m.call("record_start")
    err, snap = m.call("snapshot", interactive_only=True)
    m.call("type_ref", ref=ref_of(snap, r'textbox "Email"'), text="abc", clear=False)
    err, spec2 = m.call("export_playwright_test")
    check("append typing -> pressSequentially", "pressSequentially('abc')" in spec2, spec2)
    m.call("record_stop")
finally:
    m.close()

# default surface: no record tools
m = Mcp([], env={"CHROME_PATH": os.environ["CHROME_PATH"]})
try: check("absent by default", "record_start" not in m.tools())
finally: m.close()

# ---- run the exported spec with real Playwright
if PW and os.path.isdir(PW):
    open(os.path.join(PW, "recorded.spec.ts"), "w").write(spec)
    r = subprocess.run(["npx", "playwright", "test", "recorded.spec.ts"], cwd=PW, capture_output=True, text=True, timeout=180)
    print(r.stdout[-1200:], r.stderr[-600:])
    check("exported spec PASSES under real Playwright", r.returncode == 0, r.stdout[-800:] + r.stderr[-400:])
    # negative control: a wrong assertion must make the same spec fail
    bad = spec.replace("Saved for a@b.co", "Saved for someone else")
    open(os.path.join(PW, "recorded_bad.spec.ts"), "w").write(bad)
    r2 = subprocess.run(["npx", "playwright", "test", "recorded_bad.spec.ts", "--timeout=8000"], cwd=PW, capture_output=True, text=True, timeout=180)
    check("negative control: tampered spec FAILS", r2.returncode != 0 and "Saved for someone else" in (r2.stdout + r2.stderr), r2.stdout[-500:])
else:
    print("SKIP playwright run (set PLAYWRIGHT_DIR)")
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
