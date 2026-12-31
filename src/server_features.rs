//! MCP tools of the opt-in `network` and `guardrails` features. Kept apart
//! from `server.rs` so the core tool surface stays easy to read.

use std::time::Duration;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::{schemars, tool, tool_router, ErrorData as McpError};

use crate::network::{format_entries, NetFilter};
use crate::output::apply_budget;
use crate::explore::{ExploreOptions, EXPLORE_SCRIPT, HARD_MAX_DEPTH, HARD_MAX_PAGES};
use crate::record::{js_str, Step};
use crate::sitemap::{url_template, CrawlOptions};
use crate::uimap::{drift, fmt_date, UiMapEntry};
use crate::server::{internal_error, ChromiumServer};

/// Time given to an action's requests to start before we report them.
const NETWORK_SETTLE: Duration = Duration::from_millis(400);

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct NetworkLogParams {
    /// Resource types to include, e.g. ["xhr","fetch"] (default),
    /// ["document","script"], or ["all"].
    pub resource_types: Option<Vec<String>>,
    /// Only requests whose URL contains this text.
    pub url_contains: Option<String>,
    /// Only failed requests and HTTP status >= 400. Default: false.
    pub only_errors: Option<bool>,
    /// Only requests newer than the previous `since_last_call` query.
    /// Default: false.
    pub since_last_call: Option<bool>,
    /// Maximum number of (most recent) requests to list. Default: 30.
    pub limit: Option<u32>,
    /// Characters of each request body to show; 0 hides bodies. Default: 200.
    pub body_chars: Option<u32>,
    /// Forget all logged requests after answering. Default: false.
    pub clear: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct NetworkBodyParams {
    /// The request number shown as `#N` by `network_log`.
    pub id: u64,
    /// Maximum characters to return. Default: 4000.
    pub max_chars: Option<u32>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ConfirmParams {
    /// Why the risky action is intended (recorded in the server log).
    pub note: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct InspectLocatorsParams {
    /// CSS selector limiting the search to one region (e.g. "form#checkout").
    /// Default: the whole page.
    pub selector: Option<String>,
    /// Include elements that are not currently visible. Default: false.
    pub include_hidden: Option<bool>,
    /// Maximum number of elements to list. Default: 60.
    pub max_items: Option<u32>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CleanContentParams {
    /// CSS selector of the element to return. Default: the whole document.
    pub selector: Option<String>,
}

impl ChromiumServer {
    /// Run one of the in-page scripts of the `locators` feature and unwrap its
    /// `{ error }` convention.
    async fn run_page_script(
        &self,
        script: &str,
        options: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        let expr = crate::locators::invocation(script, &options);
        let v = self.browser.eval_js(&expr).await.map_err(internal_error)?;
        if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
            return Err(McpError::invalid_params(e.to_string(), None));
        }
        Ok(v)
    }

    /// Sequence mark taken before an action, when the caller asked for the
    /// requests it triggers and the `network` feature is on.
    pub(crate) fn net_mark(&self, include: Option<bool>) -> Option<u64> {
        if include.unwrap_or(false) {
            self.cfg.net.as_ref().map(|n| n.mark())
        } else {
            None
        }
    }

    /// Append the requests triggered since `mark` to an action's output.
    pub(crate) async fn net_tail(
        &self,
        out: String,
        mark: Option<u64>,
        include: Option<bool>,
    ) -> String {
        if !include.unwrap_or(false) {
            return out;
        }
        let (Some(net), Some(mark)) = (&self.cfg.net, mark) else {
            return format!("{out}\n(include_network ignored: start the server with --enable network)");
        };
        tokio::time::sleep(NETWORK_SETTLE).await;
        let f = NetFilter {
            after_seq: Some(mark),
            ..Default::default()
        };
        let (entries, total) = net.query(&f, false);
        if entries.is_empty() {
            format!("{out}\nNetwork: no XHR/fetch requests triggered")
        } else {
            let section = self.bound_source(
                format_entries(&entries, total, 200),
                None,
            );
            format!("{out}\nNetwork triggered by this action:\n{section}")
        }
    }
}

#[tool_router(router = network_router, vis = "pub(crate)")]
impl ChromiumServer {
    #[tool(
        description = "List recent network requests the page made (default: XHR/fetch only), one line each: `#id METHOD url status [type] mime size time body=...`. Shows which API an action calls and with what payload. Use `since_last_call` to see only what happened since the previous query, `url_contains` / `only_errors` to filter. Use `network_get_body` with the `#id` to read a response."
    )]
    async fn network_log(
        &self,
        Parameters(p): Parameters<NetworkLogParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("network_log")?;
        let net = self
            .cfg
            .net
            .as_ref()
            .ok_or_else(|| McpError::internal_error("network log is not active", None))?;
        let filter = NetFilter {
            types: NetFilter::types_from(p.resource_types),
            url_contains: p.url_contains,
            only_errors: p.only_errors.unwrap_or(false),
            after_seq: None,
            limit: p.limit.map(|n| n as usize).unwrap_or(30),
        };
        let (entries, total) = net.query(&filter, p.since_last_call.unwrap_or(false));
        let out = format_entries(&entries, total, p.body_chars.map(|n| n as usize).unwrap_or(200));
        if p.clear.unwrap_or(false) {
            net.clear();
        }
        Ok(self.bound_source(
            apply_budget(
                out,
                self.cfg.max_output_chars,
                "Lower `limit`, or filter with `url_contains`.",
            ),
            None,
        ))
    }

    #[tool(
        description = "Read the response body of a request listed by `network_log` (by its `#id`). Only available while the browser still holds the response. Binary content is reported by size only."
    )]
    async fn network_get_body(
        &self,
        Parameters(p): Parameters<NetworkBodyParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("network_get_body")?;
        let net = self
            .cfg
            .net
            .as_ref()
            .ok_or_else(|| McpError::internal_error("network log is not active", None))?;
        let (request_id, mime) = net
            .request_id_of(p.id)
            .ok_or_else(|| McpError::invalid_params(format!("no request #{} in the log", p.id), None))?;
        let (body, is_base64) = self
            .browser
            .response_body(&request_id)
            .await
            .map_err(internal_error)?;
        let max = p.max_chars.map(|n| n as usize).unwrap_or(4000);
        let text = if is_base64 {
            match crate::network::decode_text_body(&body) {
                Some(t) => t,
                None => {
                    return Ok(format!(
                        "(binary body, {} bytes, mime {})",
                        body.len() * 3 / 4,
                        mime.unwrap_or_default()
                    ))
                }
            }
        } else {
            body
        };
        let out = format!("{}\n{}", crate::snapshot::UNTRUSTED_BANNER, text);
        Ok(self.bound_source(
            apply_budget(out, max.max(1), "Raise `max_chars` to read more."),
            None,
        ))
    }
}

#[tool_router(router = guardrails_router, vis = "pub(crate)")]
impl ChromiumServer {
    #[tool(
        description = "Show the limits this server enforces: allowed origins, denied URL patterns, read-only mode, the action policy, categories needing confirmation, remaining step budget, the risky-action check, and navigations blocked so far. Read it before exploring and stay within it."
    )]
    async fn guardrails_status(&self) -> Result<String, McpError> {
        self.policy_gate("guardrails_status")?;
        let g = self
            .cfg
            .guard
            .as_ref()
            .ok_or_else(|| McpError::internal_error("guardrails are not active", None))?;
        Ok(g.status_text())
    }

    #[tool(
        description = "Approve exactly ONE blocked action: either the pending `--confirm-actions` request (the error said 'confirmation required'; the approval is bound to that one tool and expires in 60 seconds), or, if none is pending, one click whose label looks destructive (delete, log out, pay, ...). Call it only when the user wants that action, then repeat it. The approval is single-use."
    )]
    async fn guardrails_confirm(
        &self,
        Parameters(p): Parameters<ConfirmParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("guardrails_confirm")?;
        let g = self
            .cfg
            .guard
            .as_ref()
            .ok_or_else(|| McpError::internal_error("guardrails are not active", None))?;
        if let Some(what) = g.approve_pending() {
            tracing::info!(note = %p.note, approved = %what, "guardrails: confirm-actions request approved once");
            return Ok(format!(
                "Approved one use of {what}. Repeat it now (within 60 seconds)."
            ));
        }
        match g.approve_risky() {
            Some(label) => {
                tracing::info!(note = %p.note, label = %label, "guardrails: risky click approved once");
                Ok(format!(
                    "Approved one risky click: \"{label}\". Repeat it now (within 60 seconds)."
                ))
            }
            None => Ok(
                "Nothing is waiting for approval: no `--confirm-actions` request and no blocked risky click. Approvals cannot be obtained in advance."
                    .to_string(),
            ),
        }
    }
}

#[tool_router(router = locators_router, vis = "pub(crate)")]
impl ChromiumServer {
    #[tool(
        description = "List the page's interactive elements (buttons, links, inputs, selects, elements with data-testid, ...) with a RECOMMENDED Playwright locator for each, chosen by stability: getByTestId > getByLabel > getByRole(name) > getByPlaceholder > CSS. Duplicates get .nth(i); ambiguous names get exact:true. Use it to write test scripts without guessing selectors. Scope with `selector`."
    )]
    async fn inspect_locators(
        &self,
        Parameters(p): Parameters<InspectLocatorsParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("inspect_locators")?;
        let opts = serde_json::json!({
            "selector": p.selector,
            "includeHidden": p.include_hidden.unwrap_or(false),
            "maxItems": p.max_items.unwrap_or(60),
        });
        let v = self.run_page_script(crate::locators::INSPECT_SCRIPT, opts).await?;
        let total = v.get("total").and_then(|n| n.as_u64()).unwrap_or(0);
        let shown = v.get("shown").and_then(|n| n.as_u64()).unwrap_or(0);
        let lines: Vec<&str> = v
            .get("lines")
            .and_then(|l| l.as_array())
            .map(|a| a.iter().filter_map(|s| s.as_str()).collect())
            .unwrap_or_default();
        let url = self.browser.current_url().await.map_err(internal_error)?;
        let mut out = format!(
            "{}\nurl: {url}\nelements: {shown} of {total}\n",
            crate::snapshot::UNTRUSTED_BANNER
        );
        if lines.is_empty() {
            out.push_str("(no matching interactive elements)");
        } else {
            out.push_str(&lines.join("\n"));
        }
        if total > shown {
            out.push_str(&format!(
                "\n… {} more; raise `max_items` or narrow with `selector`.",
                total - shown
            ));
        }
        Ok(self
            .bound(apply_budget(
                out,
                self.cfg.max_output_chars,
                "Narrow with `selector` or lower `max_items`.",
            ))
            .await)
    }

    #[tool(
        description = "Like `get_content` but slimmed: scripts, styles, svg, iframes, comments and most attributes are removed; only id/name/type/href/value/placeholder/role/for/aria-*/data-testid and similar are kept. Typically several times smaller than raw HTML on real pages. Visibility (CSS) is not preserved, so use `inspect_locators` to see what is visible. Pass `selector` for one region."
    )]
    async fn get_content_clean(
        &self,
        Parameters(p): Parameters<CleanContentParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("get_content_clean")?;
        let v = self
            .run_page_script(
                crate::locators::CLEAN_SCRIPT,
                serde_json::json!({ "selector": p.selector }),
            )
            .await?;
        let html = v.get("html").and_then(|h| h.as_str()).unwrap_or("").to_string();
        Ok(self
            .bound(apply_budget(
                format!("{}\n{}", crate::snapshot::UNTRUSTED_BANNER, html),
                self.cfg.max_output_chars,
                "Pass a more specific `selector`.",
            ))
            .await)
    }
}

// ---------------------------------------------------------------------------
// record
// ---------------------------------------------------------------------------

/// Outcome of resolving the element an action is about to touch.
pub(crate) enum RecLoc {
    /// Not recording: nothing to do.
    Off,
    Loc(String),
    /// Recording, but no locator could be derived (reason attached).
    Unknown(String),
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RecordStartParams {
    /// Title of the generated test. Default: "recorded flow".
    pub title: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RecordAssertParams {
    /// Text that must be visible on the page now (checked before recording).
    pub text: Option<String>,
    /// Text the current URL must contain (checked before recording).
    pub url_contains: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ExportParams {
    /// Override the test title.
    pub name: Option<String>,
}

impl ChromiumServer {
    fn recording(&self) -> bool {
        self.cfg
            .recorder
            .as_ref()
            .map(|r| r.is_active())
            .unwrap_or(false)
    }

    /// Locator of the element a CSS-selector action will touch. Must be called
    /// *before* the action (it may navigate away or remove the element).
    pub(crate) async fn rec_css(&self, selector: &str) -> RecLoc {
        if !self.recording() {
            return RecLoc::Off;
        }
        match self.browser.locator_for_selector(selector).await {
            Ok(l) => RecLoc::Loc(l),
            // The CSS selector itself is a valid Playwright locator.
            Err(_) => RecLoc::Loc(format!("locator({})", js_str(selector))),
        }
    }

    /// Same for the element behind a snapshot `ref`.
    pub(crate) async fn rec_ref(&self, reference: &str) -> RecLoc {
        if !self.recording() {
            return RecLoc::Off;
        }
        match self.browser.locator_for_ref(reference).await {
            Ok(l) => RecLoc::Loc(l),
            Err(e) => RecLoc::Unknown(format!("ref {reference}: {e}")),
        }
    }

    pub(crate) fn rec_goto(&self, url: &str) {
        if let Some(r) = &self.cfg.recorder {
            r.push(Step::Goto(url.to_string()));
        }
    }

    /// Store a step for a finished action (no-op unless recording).
    pub(crate) fn rec_emit(&self, loc: RecLoc, make: impl FnOnce(String) -> Step) {
        let Some(r) = &self.cfg.recorder else { return };
        match loc {
            RecLoc::Off => {}
            RecLoc::Loc(l) => r.push(make(l)),
            RecLoc::Unknown(why) => r.push(Step::Comment(format!(
                "TODO: an action here could not be recorded ({why})"
            ))),
        }
    }

    /// Typing: `fill` when it replaces content, `pressSequentially` when it
    /// appends; plus a key press if one was requested.
    pub(crate) fn rec_type(&self, loc: RecLoc, text: &str, replace: bool, press_key: &str) {
        let Some(r) = &self.cfg.recorder else { return };
        match loc {
            RecLoc::Off => {}
            RecLoc::Loc(l) => {
                if !text.is_empty() {
                    r.push(if replace {
                        Step::Fill {
                            locator: l.clone(),
                            text: text.to_string(),
                        }
                    } else {
                        Step::Type {
                            locator: l.clone(),
                            text: text.to_string(),
                        }
                    });
                }
                if !press_key.is_empty() {
                    r.push(Step::Press {
                        locator: l,
                        key: press_key.to_string(),
                    });
                }
            }
            RecLoc::Unknown(why) => r.push(Step::Comment(format!(
                "TODO: typing here could not be recorded ({why})"
            ))),
        }
    }
}

#[tool_router(router = record_router, vis = "pub(crate)")]
impl ChromiumServer {
    #[tool(
        description = "Start recording. From now on every successful navigate, click, type and select is stored with a stable Playwright locator for the element it touched. If a page is already open its URL becomes the first step. Starting again discards the previous recording. Finish with `record_stop`, then `export_playwright_test`."
    )]
    async fn record_start(
        &self,
        Parameters(p): Parameters<RecordStartParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("record_start")?;
        let r = self
            .cfg
            .recorder
            .as_ref()
            .ok_or_else(|| McpError::internal_error("recorder is not active", None))?;
        r.start(p.title);
        let url = self.browser.current_url().await.unwrap_or_default();
        if url.starts_with("http://") || url.starts_with("https://") {
            r.push(Step::Goto(url.clone()));
            Ok(format!("Recording started (initial page: {url})."))
        } else {
            Ok("Recording started. `navigate` somewhere to begin.".to_string())
        }
    }

    #[tool(
        description = "Stop recording. The steps are kept until the next `record_start`; call `export_playwright_test` to get the script."
    )]
    async fn record_stop(&self) -> Result<String, McpError> {
        self.policy_gate("record_stop")?;
        let r = self
            .cfg
            .recorder
            .as_ref()
            .ok_or_else(|| McpError::internal_error("recorder is not active", None))?;
        let n = r.stop();
        Ok(format!(
            "Recording stopped with {n} step(s). Call `export_playwright_test` to get the script."
        ))
    }

    #[tool(
        description = "While recording, add an assertion to the script: `text` (must be visible on the page right now) and/or `url_contains` (the current URL must contain it). The condition is verified against the live page first; a false assertion is rejected and not recorded."
    )]
    async fn record_assert(
        &self,
        Parameters(p): Parameters<RecordAssertParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("record_assert")?;
        let r = self
            .cfg
            .recorder
            .as_ref()
            .ok_or_else(|| McpError::internal_error("recorder is not active", None))?;
        if !r.is_active() {
            return Err(McpError::invalid_request(
                "not recording: call `record_start` first",
                None,
            ));
        }
        if p.text.is_none() && p.url_contains.is_none() {
            return Err(McpError::invalid_params(
                "give `text` and/or `url_contains`",
                None,
            ));
        }
        let mut added = Vec::new();
        if let Some(t) = &p.text {
            let script = format!(
                "document.body.innerText.includes({})",
                serde_json::to_string(t).unwrap_or_default()
            );
            let ok = self.browser.eval_js(&script).await.map_err(internal_error)?;
            if ok != serde_json::Value::Bool(true) {
                return Err(McpError::invalid_params(
                    format!("text not found on the page, assertion not recorded: {t}"),
                    None,
                ));
            }
            r.push(Step::ExpectText(t.clone()));
            added.push("text visible");
        }
        if let Some(u) = &p.url_contains {
            let url = self.browser.current_url().await.map_err(internal_error)?;
            if !url.contains(u.as_str()) {
                return Err(McpError::invalid_params(
                    format!("current url `{url}` does not contain `{u}`, assertion not recorded"),
                    None,
                ));
            }
            r.push(Step::ExpectUrl(u.clone()));
            added.push("url contains");
        }
        Ok(format!("Recorded assertion(s): {}", added.join(", ")))
    }

    #[tool(
        description = "Return the recorded actions as a ready-to-run @playwright/test TypeScript spec (page.goto, getByRole/getByLabel/getByTestId... locators, fill, click, selectOption, expect). Works during or after recording. Actions done via eval_js or WebMCP are not recorded."
    )]
    async fn export_playwright_test(
        &self,
        Parameters(p): Parameters<ExportParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("export_playwright_test")?;
        let r = self
            .cfg
            .recorder
            .as_ref()
            .ok_or_else(|| McpError::internal_error("recorder is not active", None))?;
        Ok(self.bound_source(
            apply_budget(
                r.export(p.name.as_deref()),
                self.cfg.max_output_chars,
                "Record fewer steps per script.",
            ),
            None,
        ))
    }
}

// ---------------------------------------------------------------------------
// explore
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ExploreParams {
    /// Where to start. Default: the URL of the current page.
    pub start_url: Option<String>,
    /// Maximum pages to visit. Default: 10, maximum 50.
    pub max_pages: Option<u32>,
    /// Maximum link depth from the start page. Default: 2, maximum 5.
    pub max_depth: Option<u32>,
    /// Pages to visit per URL template; `/product/1` and `/product/2` share
    /// one template. Default: 1.
    pub per_template: Option<u32>,
    /// Only follow URLs matching one of these patterns. Patterns match the
    /// FULL URL: `*` is a wildcard (e.g. `*/docs/*`), without `*` it is a
    /// substring test. Default: all same-origin URLs.
    pub include: Option<Vec<String>>,
    /// Never follow URLs matching these patterns (same syntax as `include`).
    pub exclude: Option<Vec<String>>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ExploreGetParams {
    /// Page number from the exploration index. Omit for the index itself.
    pub page: Option<u32>,
}

#[tool_router(router = explore_router, vis = "pub(crate)")]
impl ChromiumServer {
    #[tool(
        description = "Crawl the site breadth-first from `start_url` (default: current page) in a SEPARATE tab and return a compact index: per page the title, forms, controls, API calls and link counts. Deterministic and cheap: it only follows same-origin links, never clicks or submits, skips logout/delete-style URLs, visits one page per URL template, and obeys guardrails. Use `explore_get` with a page number to read locators, forms and API calls of one page."
    )]
    async fn explore(
        &self,
        Parameters(p): Parameters<ExploreParams>,
    ) -> Result<String, McpError> {
        let store = self
            .cfg
            .explore
            .as_ref()
            .ok_or_else(|| McpError::internal_error("explore is not active", None))?;
        let remaining = self.gate("explore", false)?;
        if let (Some(g), Some(u)) = (&self.cfg.guard, &p.start_url) {
            g.check_url(u).map_err(crate::server::policy_error)?;
        }
        let opts = ExploreOptions {
            start_url: p.start_url,
            crawl: CrawlOptions {
                max_pages: (p.max_pages.unwrap_or(10) as usize).clamp(1, HARD_MAX_PAGES),
                max_depth: (p.max_depth.unwrap_or(2) as usize).min(HARD_MAX_DEPTH),
                per_template: (p.per_template.unwrap_or(1) as usize).clamp(1, 10),
                include: p.include.unwrap_or_default(),
                exclude: p.exclude.unwrap_or_default(),
            },
        };
        let map = self.browser.explore(opts).await.map_err(internal_error)?;
        let mut out = crate::sitemap::render_index(&map);
        let read_only = self
            .cfg
            .guard
            .as_ref()
            .map(|g| g.config().read_only)
            .unwrap_or(false);
        if read_only && store.out_dir.is_some() {
            out.push_str("\n(not saved: --read-only)");
        } else if let Some(dir) = &store.out_dir {
            match crate::explore::write_to_disk(&map, dir) {
                Ok(()) => out.push_str(&format!("\nSaved to {}", dir.display())),
                Err(e) => out.push_str(&format!("\n(could not write {}: {e})", dir.display())),
            }
        }
        store.set(map);
        let out = self.bound_source(
            apply_budget(out, self.cfg.max_output_chars, "Lower `max_pages`."),
            None,
        );
        Ok(Self::with_steps(out, remaining))
    }

    #[tool(
        description = "Read the last `explore` result: with no argument the index, with `page` the details of that page (headings, forms, controls with recommended Playwright locators, API calls seen while loading)."
    )]
    async fn explore_get(
        &self,
        Parameters(p): Parameters<ExploreGetParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("explore_get")?;
        let store = self
            .cfg
            .explore
            .as_ref()
            .ok_or_else(|| McpError::internal_error("explore is not active", None))?;
        let none = || McpError::invalid_request("nothing explored yet: call `explore` first", None);
        let out = match p.page {
            None => store.index().ok_or_else(none)?,
            Some(n) => store
                .page_md(n as usize)
                .ok_or_else(none)?
                .map_err(|m| McpError::invalid_params(m, None))?,
        };
        Ok(self.bound_source(
            apply_budget(
                out,
                self.cfg.max_output_chars,
                "Read a single page with `page`.",
            ),
            None,
        ))
    }
}

// ---------------------------------------------------------------------------
// uimap
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UiMapSaveParams {
    /// Name of the map, e.g. "checkout". Letters, digits, `-` and `_`.
    pub name: String,
    /// Preconditions and quirks worth remembering ("needs a logged-in
    /// customer", "table loads lazily").
    pub notes: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UiMapGetParams {
    /// Map to read. Omit to list all saved maps.
    pub name: Option<String>,
    /// Compare the saved controls with the current page and report drift.
    /// Default: true.
    pub check: Option<bool>,
}

/// What the current page looks like, for saving / comparing.
struct PageCapture {
    url: String,
    title: String,
    headings: Vec<String>,
    controls: Vec<String>,
}

impl ChromiumServer {
    async fn capture_page(&self) -> Result<PageCapture, McpError> {
        let url = self.browser.current_url().await.map_err(internal_error)?;
        let info = self
            .browser
            .eval_js(&format!("({})()", EXPLORE_SCRIPT.trim()))
            .await
            .map_err(internal_error)?;
        let controls_v = self
            .run_page_script(
                crate::locators::INSPECT_SCRIPT,
                serde_json::json!({ "includeHidden": false, "maxItems": 80 }),
            )
            .await?;
        let strs = |v: &serde_json::Value, k: &str| -> Vec<String> {
            v.get(k)
                .and_then(|a| a.as_array())
                .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        Ok(PageCapture {
            url,
            title: info.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string(),
            headings: strs(&info, "headings"),
            controls: strs(&controls_v, "lines"),
        })
    }

    /// After `navigate`: mention a saved UI map for this page and whether the
    /// page still matches it. Never fails the navigation.
    pub(crate) async fn uimap_hint(&self) -> Option<String> {
        let store = self.cfg.uimap.as_ref()?;
        let url = self.browser.current_url().await.ok()?;
        let template = url::Url::parse(&url).ok().map(|u| url_template(&u))?;
        let entries = store.find_by_template(&template);
        if entries.is_empty() {
            return None;
        }
        let live = tokio::time::timeout(Duration::from_secs(5), self.capture_page())
            .await
            .ok()?
            .ok()?;
        let mut lines = Vec::new();
        for e in &entries {
            let d = drift(&e.controls, &live.controls);
            let state = if d.is_empty() {
                "page matches it".to_string()
            } else {
                format!(
                    "DRIFT: {} control(s) added, {} removed; the map may be stale (SPA content can still be loading), use `uimap_get` for details",
                    d.added.len(),
                    d.removed.len()
                )
            };
            lines.push(format!(
                "ui-map `{}` (saved {}) exists for this page: {state}. Read it with `uimap_get`.",
                e.name,
                fmt_date(e.saved_at)
            ));
        }
        Some(lines.join("\n"))
    }
}

#[tool_router(router = uimap_router, vis = "pub(crate)")]
impl ChromiumServer {
    #[tool(
        description = "Save what is known about the CURRENT page as a named UI map: its controls with recommended Playwright locators, headings, and your `notes` (preconditions, quirks). Stored as <name>.json + <name>.md in the ui-map directory so later sessions need not re-explore. `navigate` later reminds you of the map and warns when the page has drifted from it."
    )]
    async fn uimap_save(
        &self,
        Parameters(p): Parameters<UiMapSaveParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("uimap_save")?;
        let store = self
            .cfg
            .uimap
            .as_ref()
            .ok_or_else(|| McpError::internal_error("uimap is not active", None))?;
        let name = crate::uimap::sanitize_name(&p.name)
            .map_err(|m| McpError::invalid_params(m, None))?;
        let cap = self.capture_page().await?;
        let template = url::Url::parse(&cap.url)
            .map(|u| url_template(&u))
            .map_err(|_| McpError::invalid_request("open a page with `navigate` first", None))?;
        let entry = UiMapEntry::new(
            name,
            cap.url,
            template,
            cap.title,
            p.notes.unwrap_or_default(),
            cap.headings,
            cap.controls,
        );
        let n = entry.controls.len();
        let path = store.save(&entry).map_err(internal_error)?;
        Ok(format!(
            "Saved ui-map `{}` ({} controls, fingerprint {}) to {}",
            entry.name,
            n,
            entry.fingerprint,
            path.display()
        ))
    }

    #[tool(
        description = "Read a saved UI map by name (controls with Playwright locators, notes) and, unless `check` is false, compare it with the current page: reports controls added/removed since it was saved. With no name, list the saved maps."
    )]
    async fn uimap_get(
        &self,
        Parameters(p): Parameters<UiMapGetParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("uimap_get")?;
        let store = self
            .cfg
            .uimap
            .as_ref()
            .ok_or_else(|| McpError::internal_error("uimap is not active", None))?;
        let Some(name) = p.name else {
            let all = store.list();
            if all.is_empty() {
                return Ok(self.bound_source(
                    format!("(no ui-maps saved in {})", store.dir().display()),
                    None,
                ));
            }
            let lines: Vec<String> = all
                .iter()
                .map(|e| format!("{} — {} (saved {}, {} controls)", e.name, e.url, fmt_date(e.saved_at), e.controls.len()))
                .collect();
            return Ok(self.bound_source(
                format!("{}\n{}", crate::snapshot::UNTRUSTED_BANNER, lines.join("\n")),
                None,
            ));
        };
        let entry = store
            .load(&name)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?
            .ok_or_else(|| McpError::invalid_params(format!("no ui-map named `{name}`"), None))?;
        let mut out = format!("{}\n{}", crate::snapshot::UNTRUSTED_BANNER, crate::uimap::render_md(&entry));
        if p.check.unwrap_or(true) {
            let cap = self.capture_page().await?;
            let here = url::Url::parse(&cap.url).map(|u| url_template(&u)).unwrap_or_default();
            if here == entry.template {
                out.push_str(&format!("\n## Check against the current page\n{}\n", drift(&entry.controls, &cap.controls).summary()));
            } else {
                out.push_str(&format!(
                    "\n## Check against the current page\nnot checked: the current page ({}) is not the page this map describes ({}).\n",
                    cap.url, entry.url
                ));
            }
        }
        Ok(self.bound_source(
            apply_budget(
                out,
                self.cfg.max_output_chars,
                "Use `check: false` or save smaller maps.",
            ),
            Some(&entry.url),
        ))
    }
}

// ---------------------------------------------------------------------------
// observe
// ---------------------------------------------------------------------------

/// Evaluates every page-side condition of `wait_for` in one round trip.
const WAIT_SCRIPT: &str = r#"
function (o) {
  const vis = el => { const r = el.getBoundingClientRect(), cs = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none'; };
  const out = {};
  const body = document.body ? document.body.innerText : '';
  if (o.text != null) out.text = body.includes(o.text);
  if (o.textGone != null) out.text_gone = !body.includes(o.textGone);
  if (o.selector != null) {
    const el = document.querySelector(o.selector);
    const st = o.state || 'visible';
    out.selector = st === 'attached' ? !!el : st === 'detached' ? !el : st === 'hidden' ? (!el || !vis(el)) : (!!el && vis(el));
  }
  if (o.urlContains != null) out.url = location.href.includes(o.urlContains);
  return out;
}
"#;

const NETWORK_QUIET: Duration = Duration::from_millis(500);
const WAIT_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WaitForParams {
    /// Wait until this text is visible somewhere on the page.
    pub text: Option<String>,
    /// Wait until this text is no longer on the page.
    pub text_gone: Option<String>,
    /// Wait for the element matching this CSS selector (see `state`).
    pub selector: Option<String>,
    /// For `selector`: "visible" (default), "hidden", "attached" or "detached".
    pub state: Option<String>,
    /// Wait until the current URL contains this text.
    pub url_contains: Option<String>,
    /// Wait until no request has been pending or started for 500 ms (so this always takes at least 500 ms).
    pub network_idle: Option<bool>,
    /// Give up after this many milliseconds. Default: 10000, maximum 60000.
    pub timeout_ms: Option<u32>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ConsoleLogParams {
    /// Minimum severity: "error", "warn" (default: warnings and errors),
    /// "info", "log" or "all".
    pub level: Option<String>,
    /// Only messages containing this text.
    pub contains: Option<String>,
    /// Only messages newer than the previous `since_last_call` query.
    pub since_last_call: Option<bool>,
    /// Maximum number of (most recent) messages. Default: 30.
    pub limit: Option<u32>,
    /// Forget all logged messages after answering. Default: false.
    pub clear: Option<bool>,
}

#[tool_router(router = observe_router, vis = "pub(crate)")]
impl ChromiumServer {
    #[tool(
        description = "Wait until the page reaches a state instead of guessing sleeps. Give one or more conditions (ALL must hold at once): `text` visible, `text_gone`, `selector` (+ `state`: visible/hidden/attached/detached), `url_contains`, `network_idle`. Returns as soon as they hold, or fails after `timeout_ms` (default 10 s, max 60 s) saying which condition was unmet and which requests are still pending."
    )]
    async fn wait_for(
        &self,
        Parameters(p): Parameters<WaitForParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("wait_for")?;
        let net_idle = p.network_idle.unwrap_or(false);
        let page_cond = p.text.is_some()
            || p.text_gone.is_some()
            || p.selector.is_some()
            || p.url_contains.is_some();
        if !page_cond && !net_idle {
            return Err(McpError::invalid_params(
                "give at least one condition: text, text_gone, selector, url_contains or network_idle",
                None,
            ));
        }
        if let Some(st) = &p.state {
            if !matches!(st.as_str(), "visible" | "hidden" | "attached" | "detached") {
                return Err(McpError::invalid_params(
                    "state must be visible, hidden, attached or detached",
                    None,
                ));
            }
        }
        let timeout = Duration::from_millis(p.timeout_ms.unwrap_or(10_000).clamp(100, 60_000) as u64);
        // Waiting counts as using the browser even when a poll issues no
        // browser call (network_idle only): an idle reaper must not close it.
        let _busy = self.browser.busy_guard();
        let opts = serde_json::json!({
            "text": p.text, "textGone": p.text_gone, "selector": p.selector,
            "state": p.state, "urlContains": p.url_contains,
        });
        let expr = crate::locators::invocation(WAIT_SCRIPT, &opts);
        let describe = |key: &str| -> String {
            match key {
                "text" => format!("text {:?} visible", p.text.clone().unwrap_or_default()),
                "text_gone" => format!("text {:?} gone", p.text_gone.clone().unwrap_or_default()),
                "selector" => format!(
                    "`{}` {}",
                    p.selector.clone().unwrap_or_default(),
                    p.state.clone().unwrap_or_else(|| "visible".into())
                ),
                _ => format!("url contains {:?}", p.url_contains.clone().unwrap_or_default()),
            }
        };
        let start = tokio::time::Instant::now();
        loop {
            let mut unmet: Vec<String> = Vec::new();
            let mut met: Vec<String> = Vec::new();
            if page_cond {
                match self.browser.eval_js(&expr).await {
                    Ok(v) => {
                        for key in ["text", "text_gone", "selector", "url"] {
                            if let Some(b) = v.get(key).and_then(|b| b.as_bool()) {
                                if b { met.push(describe(key)) } else { unmet.push(describe(key)) }
                            }
                        }
                    }
                    // A navigation in flight destroys the JS context: not met yet.
                    Err(_) => unmet.push("page not ready (navigation in progress?)".into()),
                }
            }
            let mut pending: Vec<String> = Vec::new();
            if net_idle {
                if let Some(net) = &self.cfg.net {
                    pending = net.pending_urls();
                    if !pending.is_empty() {
                        unmet.push(format!("network idle ({} request(s) pending)", pending.len()));
                    // The quiet period cannot start before this call did: a
                    // request triggered by the action that just ran may not
                    // have reached us yet, so "idle" is only believed after
                    // 500 ms of quiet *observed by this call*.
                    } else if net.quiet_for().min(start.elapsed()) < NETWORK_QUIET {
                        unmet.push("network idle (requests were active within the last 500 ms)".into());
                    } else {
                        met.push("network idle".into());
                    }
                }
            }
            if unmet.is_empty() {
                return Ok(format!(
                    "Condition met after {} ms: {}",
                    start.elapsed().as_millis(),
                    met.join("; ")
                ));
            }
            if start.elapsed() >= timeout {
                let mut msg = format!(
                    "timed out after {} ms; not met: {}",
                    timeout.as_millis(),
                    unmet.join("; ")
                );
                if !pending.is_empty() {
                    msg.push_str(&format!(
                        "; pending: {}",
                        pending.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
                    ));
                }
                return Err(McpError::internal_error(msg, None));
            }
            tokio::time::sleep(WAIT_POLL).await;
        }
    }

    #[tool(
        description = "Console messages and uncaught page errors since the page loaded: `#id level [source] text (location) (xN)`. Default shows warnings and errors only; `level`: error | warn | info | log | all. `since_last_call` returns only what is new since the previous such query, which answers \"did that action break something?\". Sources: console, exception, browser (failed loads, CSP, deprecations). Identical consecutive messages are collapsed."
    )]
    async fn console_log(
        &self,
        Parameters(p): Parameters<ConsoleLogParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("console_log")?;
        let log = self
            .cfg
            .console
            .as_ref()
            .ok_or_else(|| McpError::internal_error("console log is not active", None))?;
        let min_rank = crate::console::threshold(p.level.as_deref())
            .map_err(|m| McpError::invalid_params(m, None))?;
        let filter = crate::console::ConsoleFilter {
            min_rank,
            contains: p.contains,
            after_seq: None,
            limit: p.limit.map(|n| n as usize).unwrap_or(30),
        };
        let (entries, total) = log.query(&filter, p.since_last_call.unwrap_or(false));
        let out = crate::console::format_entries(&entries, total);
        if p.clear.unwrap_or(false) {
            log.clear();
        }
        Ok(self.bound_source(
            apply_budget(
                out,
                self.cfg.max_output_chars,
                "Lower `limit` or filter with `contains`.",
            ),
            None,
        ))
    }
}

// ---------------------------------------------------------------------------
// tabs
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TabNewParams {
    /// URL to open in the new tab. Omit for a blank tab.
    pub url: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TabIdParams {
    /// Tab id from `tab_list` (the first 4+ characters are enough).
    pub id: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TabCloseParams {
    /// Tab id from `tab_list`. Omit to close the current tab.
    pub id: Option<String>,
}

impl ChromiumServer {
    /// A recording is a single-page script; flag multi-tab flows honestly.
    fn rec_tab_note(&self, what: &str) {
        if let Some(r) = &self.cfg.recorder {
            r.push(Step::Comment(format!(
                "TODO: the flow {what} here; this script assumes a single page"
            )));
        }
    }
}

#[tool_router(router = tabs_router, vis = "pub(crate)")]
impl ChromiumServer {
    #[tool(
        description = "Open a new tab (optionally at `url`) and make it the current tab: every other tool then acts on it. The previous tab stays open; return to it with `tab_switch`. Snapshot refs are reset."
    )]
    async fn tab_new(
        &self,
        Parameters(p): Parameters<TabNewParams>,
    ) -> Result<String, McpError> {
        let remaining = self.gate("tab_new", false)?;
        if let (Some(g), Some(u)) = (&self.cfg.guard, &p.url) {
            if let Err(msg) = g.check_url(u) {
                g.note_blocked(u);
                return Err(crate::server::policy_error(msg));
            }
        }
        let t = self.browser.tab_new(p.url.as_deref()).await.map_err(internal_error)?;
        self.rec_tab_note("opened a new tab");
        Ok(Self::with_steps(
            format!("Opened tab {} (now current): {} \"{}\"", t.id, t.url, t.title),
            remaining,
        ))
    }

    #[tool(
        description = "List all open tabs: `id url \"title\"`, the current one marked with *. Tabs opened by the page itself (popups, target=_blank links) appear here too."
    )]
    async fn tab_list(&self) -> Result<String, McpError> {
        self.policy_gate("tab_list")?;
        let tabs = self.browser.tab_list().await.map_err(internal_error)?;
        Ok(crate::tabs::format_tabs(&tabs))
    }

    #[tool(
        description = "Make another tab current (by the id shown in `tab_list`; the first 4+ characters are enough) and bring it to the front. Snapshot refs from the previous tab are discarded: take a new `snapshot`."
    )]
    async fn tab_switch(
        &self,
        Parameters(p): Parameters<TabIdParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("tab_switch")?;
        let t = self.browser.tab_switch(&p.id).await.map_err(|e| {
            McpError::invalid_params(format!("{e:#}"), None)
        })?;
        self.rec_tab_note("switched tabs");
        Ok(format!("Current tab is now {}: {} \"{}\"", t.id, t.url, t.title))
    }

    #[tool(
        description = "Close a tab (default: the current one). If the current tab is closed another tab becomes current; closing the last tab opens a fresh blank one."
    )]
    async fn tab_close(
        &self,
        Parameters(p): Parameters<TabCloseParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("tab_close")?;
        let out = self
            .browser
            .tab_close(p.id.as_deref())
            .await
            .map_err(|e| McpError::invalid_params(format!("{e:#}"), None))?;
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// archive
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SaveMhtmlParams {
    /// File name without extension (letters, digits, `-`, `_`).
    pub name: String,
    /// Replace an existing file of that name. Default: false.
    pub overwrite: Option<bool>,
    /// Refuse archives larger than this many bytes. Default: 52428800 (50 MB).
    pub max_bytes: Option<u64>,
}

#[tool_router(router = archive_router, vis = "pub(crate)")]
impl ChromiumServer {
    #[tool(
        description = "Save the current page (HTML, images, CSS) as ONE self-contained .mhtml file on the server's disk, below the configured save directory, and return its path and size. Use it to keep an offline copy or attach evidence to a bug report; the content itself is never returned. Refuses to overwrite unless `overwrite` is true."
    )]
    async fn save_mhtml(
        &self,
        Parameters(p): Parameters<SaveMhtmlParams>,
    ) -> Result<String, McpError> {
        self.policy_gate("save_mhtml")?;
        let dir = self
            .cfg
            .save_dir
            .as_ref()
            .ok_or_else(|| McpError::internal_error("archive is not active", None))?;
        let path = crate::archive::plan_path(dir, &p.name, p.overwrite.unwrap_or(false), |p| p.exists())
            .map_err(|m| McpError::invalid_params(m, None))?;
        let url = self.browser.current_url().await.map_err(internal_error)?;
        let data = self.browser.capture_mhtml().await.map_err(internal_error)?;
        let max = p
            .max_bytes
            .map(|n| n as usize)
            .unwrap_or(crate::archive::DEFAULT_MAX_BYTES);
        let n = crate::archive::write_archive(dir, &path, &data, max).map_err(|e| {
            McpError::invalid_params(format!("{e:#}"), None)
        })?;
        Ok(format!("Saved {url} ({n} bytes) to {}", path.display()))
    }
}
