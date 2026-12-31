//! Thin wrapper around a single lazily-launched chromiumoxide `Browser` +
//! `Page`, shared across all MCP tool calls.
//!
//! Chrome is expensive to start, so we launch it once on first use and keep
//! it (and one "current" page) alive for the lifetime of the MCP server
//! process. All access goes through a `tokio::sync::Mutex` so tool calls are
//! serialized against the single page (simple and predictable for an LLM
//! driving the browser turn by turn).

use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use chromiumoxide::cdp::browser_protocol::page::{CaptureScreenshotFormat, PrintToPdfParams};
use chromiumoxide::page::ScreenshotParams;
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures::StreamExt;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::console::ConsoleLog;
use crate::guardrails::Guard;
use crate::network::NetLog;
use crate::snapshot::RefStore;

static PROFILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A temp profile directory name that is unique within this process and
/// (via pid + time) across processes.
pub(crate) fn unique_profile_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "chromium-mcp-profile-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        PROFILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ))
}

/// Counts operations in flight so an idle reaper never closes a browser that
/// is in the middle of one (e.g. a long `explore`). When the operation ends the
/// "last used" time is refreshed too: idleness is measured from the *end* of
/// the last call, otherwise a call that ran longer than the idle limit would
/// get its browser closed the instant it finished.
pub(crate) struct BusyGuard<'a> {
    busy: &'a std::sync::atomic::AtomicUsize,
    last_used: &'a std::sync::Mutex<std::time::Instant>,
}

impl<'a> BusyGuard<'a> {
    fn new(
        busy: &'a std::sync::atomic::AtomicUsize,
        last_used: &'a std::sync::Mutex<std::time::Instant>,
    ) -> Self {
        busy.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self { busy, last_used }
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        // Refresh first, then release: the reaper must never observe "not busy"
        // together with a stale timestamp.
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) = std::time::Instant::now();
        self.busy.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) struct Session {
    pub(crate) browser: Arc<Mutex<Browser>>,
    // Keep the CDP event-loop handler task alive for as long as the browser is.
    _handler_task: JoinHandle<()>,
    /// The "current" tab: every tool acts on this page.
    pub(crate) page: Page,
    profile_dir: std::path::PathBuf,
}

pub struct BrowserManager {
    headless: bool,
    chrome_path: Option<String>,
    chrome_flags: Vec<String>,
    pub(crate) session: Mutex<Option<Session>>,
    /// Refs handed out by the opt-in `snapshot` feature. Empty (and never
    /// touched) unless that feature is used.
    pub(crate) refs: Mutex<RefStore>,
    /// Opt-in `network` feature: request log fed from CDP events.
    pub(crate) net: Option<Arc<NetLog>>,
    /// Opt-in `guardrails` feature: navigation policy, budget, risky actions.
    pub(crate) guard: Option<Arc<Guard>>,
    /// Opt-in `observe` feature: console / page-error log.
    pub(crate) console: Option<Arc<ConsoleLog>>,
    /// When a tool last used the browser (for the idle reaper).
    last_used: std::sync::Mutex<std::time::Instant>,
    /// Operations currently running against the browser.
    busy: std::sync::atomic::AtomicUsize,
    /// Target ids of pages the optional features (network log, console log,
    /// guardrails) are already attached to. Shared with the popup watcher
    /// task so a page is never attached twice.
    pub(crate) attached: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

/// Attach optional-feature hooks to `page` once per target id.
async fn attach_hooks_to(
    attached: &Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    net: Option<Arc<NetLog>>,
    console: Option<Arc<ConsoleLog>>,
    guard: Option<Arc<Guard>>,
    page: &Page,
) -> Result<()> {
    {
        let mut set = attached.lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(page.target_id().inner().clone()) {
            return Ok(());
        }
    }
    if let Some(net) = &net {
        crate::network::attach(page, net.clone()).await?;
    }
    if let Some(console) = &console {
        crate::console::attach(page, console.clone()).await?;
    }
    if let Some(guard) = &guard {
        crate::guardrails::attach(page, guard.clone()).await?;
    }
    Ok(())
}

impl BrowserManager {
    pub fn new(headless: bool, chrome_path: Option<String>) -> Self {
        let chrome_flags = std::env::var("CHROME_FLAGS")
            .unwrap_or_default()
            .split_whitespace()
            .map(String::from)
            .collect();
        Self {
            headless,
            chrome_path,
            chrome_flags,
            session: Mutex::new(None),
            refs: Mutex::new(RefStore::default()),
            net: None,
            guard: None,
            console: None,
            last_used: std::sync::Mutex::new(std::time::Instant::now()),
            busy: std::sync::atomic::AtomicUsize::new(0),
            attached: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        }
    }

    /// Attach the optional feature state. Call before sharing the manager.
    pub fn with_hooks(
        mut self,
        net: Option<Arc<NetLog>>,
        guard: Option<Arc<Guard>>,
        console: Option<Arc<ConsoleLog>>,
    ) -> Self {
        self.net = net;
        self.guard = guard;
        self.console = console;
        self
    }

    /// Ensure a browser + page exist (launching one if needed), then run
    /// `f` against a clone of the current page while holding the lock.
    pub(crate) async fn with_page<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(Page) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        self.touch();
        let _busy = BusyGuard::new(&self.busy, &self.last_used);
        let mut guard = self.session.lock().await;
        if guard.is_none() {
            let mut builder = BrowserConfig::builder();
            if !self.headless {
                builder = builder.with_head();
            }
            if let Some(ref path) = self.chrome_path {
                builder = builder.chrome_executable(path);
            }
            // Use a per-process profile dir instead of chromiumoxide's fixed
            // default (`%TEMP%/chromiumoxide-runner`). If a previous run was
            // killed ungracefully and left an orphaned Chrome process behind,
            // a shared/fixed profile dir means every future launch collides
            // with that stale lock and dies immediately. A unique dir per
            // process sidesteps that entirely.
            // The sequence number keeps two browsers started in the same
            // millisecond (e.g. isolated HTTP sessions) from sharing a dir.
            let profile_dir = unique_profile_dir();
            builder = builder.user_data_dir(&profile_dir);
            for flag in &self.chrome_flags {
                // chromiumoxide's `arg()` treats a bare string as a switch *key*
                // and re-adds the `--` prefix itself, so passing
                // "--enable-features=X" through it yields the nonsense switch
                // "----enable-features=X". Split on the first `=` and hand
                // chromiumoxide a (key, value) pair instead; it then merges the
                // value into any default for the same switch (one
                // `--enable-features=a,b` on the final command line) rather than
                // emitting a duplicate that Chrome would ignore.
                match flag.split_once('=') {
                    Some((key, value)) => {
                        let key = key.strip_prefix("--").unwrap_or(key);
                        builder = builder.arg((key, value));
                    }
                    None => {
                        let key = flag.strip_prefix("--").unwrap_or(flag);
                        builder = builder.arg(key);
                    }
                }
            }
            let config = builder
                .no_sandbox()
                .build()
                .map_err(|e| anyhow!("failed to build browser config: {e}"))?;

            let (browser, mut handler) = Browser::launch(config)
                .await
                .context("failed to launch chrome/chromium (is it installed and on PATH?)")?;

            let _handler_task = tokio::spawn(async move {
                while let Some(event) = handler.next().await {
                    if let Err(e) = event {
                        tracing::warn!("chromiumoxide handler error: {e}");
                        break;
                    }
                }
            });

            let page = browser.new_page("about:blank").await?;

            // Opt-in features hook into the page before its first navigation
            // so no request or document load is missed.
            self.attach_hooks(&page).await?;
            // Watch for pages the site itself opens (window.open,
            // target=_blank): attach the same hooks as soon as the target
            // appears, not only when the agent switches to the tab. The
            // guard script additionally blocks off-list window.open/_blank
            // navigations in the opener, covering the first request.
            let browser = Arc::new(Mutex::new(browser));
            self.spawn_popup_watcher(browser.clone()).await;

            *guard = Some(Session {
                browser,
                _handler_task,
                page,
                profile_dir,
            });
        }

        let page = guard.as_ref().unwrap().page.clone();
        drop(guard);
        f(page).await
    }

    /// The shared browser handle (session must exist).
    pub(crate) async fn browser_arc(&self) -> Result<Arc<Mutex<Browser>>> {
        let guard = self.session.lock().await;
        guard
            .as_ref()
            .map(|s| s.browser.clone())
            .ok_or_else(|| anyhow!("browser session is not available"))
    }

    pub async fn navigate(&self, url: &str) -> Result<String> {
        let title = self
            .with_page(|page| async move {
            page.goto(url).await?;
            page.wait_for_navigation().await?;
            let title = page.get_title().await?.unwrap_or_default();
            Ok(title)
        })
        .await?;
        // A navigation means a new document: any snapshot refs are stale.
        self.refs.lock().await.reset();
        Ok(title)
    }

    /// Attach the enabled optional features (request log, console log,
    /// navigation guardrails) to `page`. Idempotent per target: the popup
    /// watcher and explicit tab handling may both try.
    pub(crate) async fn attach_hooks(&self, page: &Page) -> Result<()> {
        attach_hooks_to(
            &self.attached,
            self.net.clone(),
            self.console.clone(),
            self.guard.clone(),
            page,
        )
        .await
    }

    /// Spawn the task that attaches hooks to pages the site opens itself.
    async fn spawn_popup_watcher(&self, browser: Arc<Mutex<Browser>>) {
        if self.net.is_none() && self.console.is_none() && self.guard.is_none() {
            return;
        }
        use chromiumoxide::cdp::browser_protocol::target::EventTargetCreated;
        let mut events = match browser.lock().await.event_listener::<EventTargetCreated>().await {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("popup watcher unavailable: {e}");
                return;
            }
        };
        let attached = self.attached.clone();
        let net = self.net.clone();
        let console = self.console.clone();
        let guard = self.guard.clone();
        tokio::spawn(async move {
            while let Some(ev) = events.next().await {
                if ev.target_info.r#type != "page" {
                    continue;
                }
                let target_id = ev.target_info.target_id.clone();
                // The target exists before its session/page is ready;
                // retry briefly instead of giving up on the popup.
                let mut page = None;
                for _ in 0..50 {
                    match browser.lock().await.get_page(target_id.clone()).await {
                        Ok(p) => {
                            page = Some(p);
                            break;
                        }
                        Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                    }
                }
                match page.ok_or_else(|| anyhow!("page not ready")) {
                    Ok(page) => {
                        if let Err(e) = attach_hooks_to(
                            &attached,
                            net.clone(),
                            console.clone(),
                            guard.clone(),
                            &page,
                        )
                        .await
                        {
                            tracing::warn!("popup watcher could not attach hooks: {e}");
                        }
                    }
                    Err(e) => tracing::warn!("popup watcher could not get page: {e}"),
                }
            }
        });
    }

    /// Run `f` on a brand-new tab of the same browser, then close it. The
    /// shared page is untouched, so a long job (e.g. `explore`) never disturbs
    /// what the agent is looking at. The guardrails navigation policy is
    /// applied to the new tab as well.
    pub(crate) async fn with_new_tab<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(Page) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        // Busy for the whole job, not just while the tab is being opened.
        let _busy = BusyGuard::new(&self.busy, &self.last_used);
        // Make sure Chrome is running (launches it on first use).
        self.with_page(|_| async { Ok(()) }).await?;
        let browser = self.browser_arc().await?;
        let page = browser.lock().await.new_page("about:blank").await?;
        // Claim the target so the popup watcher does not attach twice;
        // only guardrails hook into the explore tab (its requests should
        // not pollute the network/console logs).
        let claimed = self
            .attached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(page.target_id().inner().clone());
        if claimed {
            if let Some(g) = &self.guard {
                crate::guardrails::attach(&page, g.clone()).await?;
            }
        }
        let result = f(page.clone()).await;
        let _ = page.close().await;
        result
    }

    pub async fn current_url(&self) -> Result<String> {
        self.with_page(|page| async move { Ok(page.url().await?.unwrap_or_default()) })
            .await
    }

    /// Current URL without launching Chrome just to answer (for labelling
    /// output with its origin). `None` when no browser is running.
    pub async fn current_url_if_running(&self) -> Option<String> {
        let page = {
            let guard = self.session.lock().await;
            guard.as_ref()?.page.clone()
        };
        page.url().await.ok().flatten()
    }

    /// Returns the full page HTML, or (if `selector` is given) the inner
    /// HTML of the first matching element.
    pub async fn get_content(&self, selector: Option<String>) -> Result<String> {
        self.with_page(|page| async move {
            match selector {
                None => Ok(page.content().await?),
                Some(sel) => {
                    let el = page
                        .find_element(&sel)
                        .await
                        .with_context(|| format!("no element matching selector `{sel}`"))?;
                    Ok(el.inner_html().await?.unwrap_or_default())
                }
            }
        })
        .await
    }

    /// Returns the visible (rendered) text of the first element matching
    /// `selector`, or of the whole page (`body`) if no selector is given.
    pub async fn get_text(&self, selector: Option<String>) -> Result<String> {
        let sel = selector.unwrap_or_else(|| "body".to_string());
        self.with_page(|page| async move {
            let el = page
                .find_element(&sel)
                .await
                .with_context(|| format!("no element matching selector `{sel}`"))?;
            Ok(el.inner_text().await?.unwrap_or_default())
        })
        .await
    }

    pub async fn click(&self, selector: &str) -> Result<()> {
        let selector = selector.to_string();
        self.with_page(|page| async move {
            page.find_element(&selector)
                .await
                .with_context(|| format!("no element matching selector `{selector}`"))?
                .click()
                .await?;
            Ok(())
        })
        .await
    }

    /// Click the element matched by `selector`, type `text` into it, and
    /// optionally press a key afterwards (e.g. "Enter" to submit a form).
    pub async fn type_text(
        &self,
        selector: &str,
        text: &str,
        press_key_after: Option<&str>,
    ) -> Result<()> {
        let selector = selector.to_string();
        let text = text.to_string();
        let press_key_after = press_key_after.map(|k| k.to_string());
        self.with_page(|page| async move {
            let el = page
                .find_element(&selector)
                .await
                .with_context(|| format!("no element matching selector `{selector}`"))?;
            el.click().await?.type_str(&text).await?;
            if let Some(key) = press_key_after {
                el.press_key(&key).await?;
            }
            Ok(())
        })
        .await
    }

    pub async fn eval_js(&self, script: &str) -> Result<Value> {
        let script = script.to_string();
        self.with_page(|page| async move {
            let result = page.evaluate(script).await?;
            Ok(result.into_value().unwrap_or(Value::Null))
        })
        .await
    }

    /// Discover WebMCP tools registered by the current page.
    ///
    /// Prefers the standard surface (`document.modelContext` /
    /// `navigator.modelContext` -> `getTools()`), and falls back to Chromium's
    /// testing interface (`navigator.modelContextTesting.listTools()`).
    /// Returns `{ available, source, tools }` so callers can tell "no API" apart
    /// from "API present, no tools".
    pub async fn webmcp_list(&self) -> Result<Value> {
        const SCRIPT: &str = r#"(async () => {
  const mc = document.modelContext || navigator.modelContext;
  const tst = navigator.modelContextTesting;
  const norm = (t) => {
    let schema = t.inputSchema;
    if (typeof schema === 'string') { try { schema = JSON.parse(schema); } catch (_) {} }
    return { name: t.name, description: t.description || '', inputSchema: schema ?? null };
  };
  try {
    if (mc && typeof mc.getTools === 'function') {
      const tools = await mc.getTools();
      return JSON.stringify({ available: true, source: 'modelContext', tools: tools.map(norm) });
    }
    if (tst && typeof tst.listTools === 'function') {
      const tools = await tst.listTools();
      return JSON.stringify({ available: true, source: 'modelContextTesting', tools: Array.from(tools).map(norm) });
    }
    return JSON.stringify({ available: false, source: null, tools: [] });
  } catch (e) {
    return JSON.stringify({ available: true, error: String((e && e.message) || e), tools: [] });
  }
})()"#;
        let raw = self.eval_js(SCRIPT).await?;
        let text = raw
            .as_str()
            .ok_or_else(|| anyhow!("unexpected non-string result from WebMCP discovery script"))?;
        serde_json::from_str(text).context("failed to parse WebMCP discovery result")
    }

    /// Execute a WebMCP tool registered by the current page.
    ///
    /// `arguments` is embedded as a JS object literal, so no argument content
    /// is ever interpreted as code. The JSON-string form is kept as a fallback
    /// because `navigator.modelContextTesting.executeTool` wants a string while
    /// `document.modelContext.executeTool` wants an object.
    pub async fn webmcp_call(&self, name: &str, arguments: &Value) -> Result<Value> {
        let args_json = serde_json::to_string(arguments)?;
        // Double-encode: JSON string literal of the JSON text.
        let name_lit = serde_json::to_string(name)?;
        let args_lit = serde_json::to_string(&args_json)?;

        let script = format!(
            r#"(async () => {{
  const name = {name_lit};
  const argsJson = {args_lit};
  let args;
  try {{
    args = (argsJson && typeof argsJson === 'string') ? JSON.parse(argsJson) : {args_json:?};
  }} catch (_) {{
    args = {{}};
  }}
  const mc = document.modelContext || navigator.modelContext;
  const tst = navigator.modelContextTesting;
  const parse = (r) => {{
    if (typeof r === 'string') {{ try {{ return JSON.parse(r); }} catch (_) {{ return r; }} }}
    return r;
  }};
  try {{
    let result;
    if (mc && typeof mc.getTools === 'function' && typeof mc.executeTool === 'function') {{
      const tools = await mc.getTools();
      const tool = tools.find((t) => t.name === name);
      if (!tool) return JSON.stringify({{ ok: false, error: 'no WebMCP tool named ' + name, available: tools.map((t) => t.name) }});
      try {{
        result = await mc.executeTool(tool, args);
      }} catch (_) {{
        try {{
          result = await mc.executeTool(tool, argsJson);
        }} catch (e2) {{
          throw e2;
        }}
      }}
    }} else if (tst && typeof tst.executeTool === 'function') {{
      try {{
        result = await tst.executeTool(name, args);
      }} catch (_) {{
        result = await tst.executeTool(name, argsJson);
      }}
    }} else {{
      return JSON.stringify({{ ok: false, error: 'WebMCP is not available on this page/browser' }});
    }}
    // executeTool resolves to null when the call triggered a navigation.
    return JSON.stringify({{ ok: true, result: result === undefined ? null : parse(result), navigated: result === null }});
  }} catch (e) {{
    return JSON.stringify({{ ok: false, error: String((e && e.message) || e) }});
  }}
}})()"#
        );
        let raw = self.eval_js(&script).await?;
        let text = raw
            .as_str()
            .ok_or_else(|| anyhow!("unexpected non-string result from WebMCP call script"))?;
        serde_json::from_str(text).context("failed to parse WebMCP call result")
    }

    /// Returns PNG bytes of the current page.
    pub async fn screenshot(&self, full_page: bool) -> Result<Vec<u8>> {
        self.with_page(|page| async move {
            let params = ScreenshotParams::builder()
                .format(CaptureScreenshotFormat::Png)
                .full_page(full_page)
                .build();
            Ok(page.screenshot(params).await?)
        })
        .await
    }

    /// Returns PDF bytes of the current page. Only works in headless mode.
    pub async fn pdf(&self) -> Result<Vec<u8>> {
        self.with_page(|page| async move { Ok(page.pdf(PrintToPdfParams::default()).await?) })
            .await
    }

    /// Mark the browser as in use for as long as the returned guard lives, for
    /// tools that wait without issuing browser calls (so the idle reaper
    /// leaves the session alone).
    pub(crate) fn busy_guard(&self) -> BusyGuard<'_> {
        self.touch();
        BusyGuard::new(&self.busy, &self.last_used)
    }

    fn touch(&self) {
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) = std::time::Instant::now();
    }

    /// Close the browser if no operation is running and nothing used it for
    /// `idle`. The next tool call simply starts a fresh browser. Returns
    /// whether it closed one.
    pub async fn close_if_idle(&self, idle: std::time::Duration) -> bool {
        if self.busy.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            return false;
        }
        let idle_for = self.last_used.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
        if idle_for < idle {
            return false;
        }
        if self.session.lock().await.is_none() {
            return false;
        }
        // Re-check: a call may have started while we waited for the lock.
        if self.busy.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            return false;
        }
        let _ = self.close().await;
        true
    }

    pub async fn close(&self) -> Result<()> {
        self.refs.lock().await.reset();
        self.attached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut guard = self.session.lock().await;
        if let Some(mut session) = guard.take() {
            let _ = session.browser.lock().await.close().await;
            let _ = session.browser.lock().await.wait().await;
            // Best-effort cleanup; a locked/in-use file here isn't fatal.
            let _ = std::fs::remove_dir_all(&session.profile_dir);
        }
        Ok(())
    }
}

#[cfg(test)]
mod busy_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[test]
    fn guard_counts_and_refreshes_last_used_on_drop() {
        let busy = AtomicUsize::new(0);
        let old = Instant::now() - Duration::from_secs(60);
        let last = Mutex::new(old);
        {
            let _a = BusyGuard::new(&busy, &last);
            let _b = BusyGuard::new(&busy, &last);
            assert_eq!(busy.load(Ordering::SeqCst), 2);
            // still stale while running: the reaper relies on `busy` instead
            assert!(last.lock().unwrap().elapsed() >= Duration::from_secs(59));
        }
        assert_eq!(busy.load(Ordering::SeqCst), 0);
        // a long call that just finished is NOT considered idle
        assert!(last.lock().unwrap().elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn profile_dirs_never_repeat_even_in_the_same_millisecond() {
        let dirs: std::collections::HashSet<_> = (0..1000).map(|_| unique_profile_dir()).collect();
        assert_eq!(dirs.len(), 1000);
    }
}
