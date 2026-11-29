"""Protocol-level checks of the tool surface. Needs no browser."""
import os, sys
sys.path.insert(0, os.path.dirname(__file__))
from mcp_client import Mcp

def tools(args, env=None):
    m = Mcp(args, env=env)
    try: return set(m.tools())
    finally: m.p.kill()

CORE = {"click", "close_browser", "eval_js", "get_content", "get_text", "get_url", "navigate", "pdf",
        "screenshot", "type_text", "webmcp_call_tool", "webmcp_list_tools"}
FEAT = {
    "snapshot": {"snapshot", "click_ref", "type_ref", "select_ref"},
    "network": {"network_log", "network_get_body"},
    "guardrails": {"guardrails_status", "guardrails_confirm"},
    "locators": {"inspect_locators", "get_content_clean"},
    "record": {"record_start", "record_stop", "record_assert", "export_playwright_test"},
    "explore": {"explore", "explore_get"},
    "uimap": {"uimap_save", "uimap_get"},
    "observe": {"wait_for", "console_log"},
    "tabs": {"tab_new", "tab_list", "tab_switch", "tab_close"},
    "archive": {"save_mhtml"},
}
fails = []
def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  -> {detail}"))
    if not cond: fails.append(name)

base = tools([])
check("default surface is exactly the 12 original tools", base == CORE, str(sorted(base ^ CORE)))
for f, extra in FEAT.items():
    t = tools(["--enable", f])
    check(f"--enable {f} adds exactly {sorted(extra)}", t == CORE | extra, str(sorted(t ^ (CORE | extra))))
allx = set().union(*FEAT.values())
check("--enable all adds every feature", tools(["--enable", "all"]) == CORE | allx)
check("env var works", tools([], {"CHROMIUM_MCP_ENABLE": "network,locators"}) == CORE | FEAT["network"] | FEAT["locators"])
check("comma list + repeats", tools(["--enable", "snapshot,network", "--enable", "network"]) == CORE | FEAT["snapshot"] | FEAT["network"])
print("\nFAILED:", fails if fails else "none"); sys.exit(1 if fails else 0)
