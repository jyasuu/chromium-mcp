//! Guardrails (feature: `guardrails`).
//!
//! Keeps autonomous exploration inside a box:
//!
//! * `--allow-origin` / `--deny-url-pattern`: where the browser may talk to
//!   at all. Enforced on the `navigate` tool, on every network request
//!   (documents, sub-resources, fetch/XHR, ...) through the CDP `Fetch`
//!   domain, and — for the channels `Fetch` cannot see (WebSocket,
//!   EventSource, `sendBeacon`) — by a guard script injected before page
//!   scripts run. WebRTC is disabled while the fence is up.
//! * `--max-steps`: a budget of state-changing tool calls; the remaining count
//!   is appended to each action's output.
//! * `--read-only`: no clicking, typing, `eval_js` or WebMCP calls.
//! * `--action-policy <file>`: deny whole categories of action (or single
//!   tools) outright, or default-deny with an allow-list.
//! * `--confirm-actions <list>`: categories (or single tools) that need a
//!   `guardrails_confirm` approval before each single use, e.g. `eval`.
//! * A risky-action check: clicking something whose label looks destructive
//!   (delete, log out, pay, ...) is refused until a human-visible
//!   `guardrails_confirm` call approves that single action.
//!
//! [`Guard`] is plain state with no CDP dependency, so every rule is unit
//! tested. [`attach`] adds the network-level enforcement.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams, RequestPattern,
};
use chromiumoxide::cdp::browser_protocol::network::ErrorReason;
use chromiumoxide::Page;
use futures::StreamExt;
use url::Url;

use crate::browser::BrowserManager;

/// Labels containing any of these (case-insensitive) are treated as risky.
const DEFAULT_RISKY_WORDS: &[&str] = &[
    "delete",
    "remove account",
    "deactivate",
    "close account",
    "log out",
    "logout",
    "sign out",
    "signout",
    "unsubscribe",
    "pay now",
    "place order",
    "buy now",
    "purchase",
    "confirm payment",
    "submit order",
    "刪除",
    "删除",
    "登出",
    "登出帳號",
    "註銷",
    "停用",
    "取消訂閱",
    "付款",
    "購買",
    "购买",
    "下單",
    "確認付款",
];

/// How long a confirmation request (and the approval it produces) stays
/// valid. After that the action must be requested again, so a stale approval
/// cannot unlock an action long after a human looked at it.
pub const CONFIRM_TTL: Duration = Duration::from_secs(60);

/// Action categories a policy / confirmation list can name. A tool belongs
/// to one or more categories (e.g. `screenshot` is both `snapshot` and
/// `file_write` because it also writes a PNG to disk); a list entry matches
/// a tool when it equals the tool's name or one of its categories.
pub const ACTION_CATEGORIES: &[&str] = &[
    "navigate",
    "click",
    "fill",
    "eval",
    "webmcp",
    "snapshot",
    "get",
    "network",
    "wait",
    "file_write",
    "record",
    "tab",
    "close",
    "confirm",
];

/// Every tool name a policy entry may name directly.
pub const POLICY_TOOLS: &[&str] = &[
    "navigate",
    "get_url",
    "get_content",
    "get_text",
    "click",
    "type_text",
    "eval_js",
    "webmcp_list_tools",
    "webmcp_call_tool",
    "screenshot",
    "pdf",
    "close_browser",
    "snapshot",
    "click_ref",
    "select_ref",
    "type_ref",
    "network_log",
    "network_get_body",
    "guardrails_status",
    "guardrails_confirm",
    "inspect_locators",
    "get_content_clean",
    "record_start",
    "record_stop",
    "record_assert",
    "export_playwright_test",
    "explore",
    "explore_get",
    "uimap_save",
    "uimap_get",
    "wait_for",
    "console_log",
    "tab_new",
    "tab_list",
    "tab_switch",
    "tab_close",
    "save_mhtml",
];

/// Categories of one tool. Unknown tools have none (they can still be named
/// directly in a policy).
pub fn categories_of(tool: &str) -> &'static [&'static str] {
    match tool {
        "navigate" => &["navigate"],
        // explore also writes its index to --explore-dir when configured
        "explore" => &["navigate", "file_write"],
        "click" | "click_ref" => &["click"],
        "type_text" | "type_ref" | "select_ref" => &["fill"],
        "eval_js" => &["eval"],
        "webmcp_call_tool" => &["webmcp"],
        "snapshot" | "pdf" => &["snapshot"],
        "screenshot" => &["snapshot", "file_write"],
        "save_mhtml" | "uimap_save" => &["file_write"],
        "network_log" | "network_get_body" => &["network", "get"],
        "wait_for" => &["wait"],
        "record_start" | "record_stop" | "record_assert" | "export_playwright_test" => {
            &["record"]
        }
        "tab_new" => &["navigate", "tab"],
        "tab_list" => &["tab", "get"],
        "tab_switch" => &["tab"],
        "tab_close" => &["tab", "close"],
        "close_browser" => &["close"],
        "guardrails_confirm" => &["confirm"],
        "get_url" | "get_content" | "get_text" | "webmcp_list_tools" | "guardrails_status"
        | "inspect_locators" | "get_content_clean" | "explore_get" | "uimap_get"
        | "console_log" => &["get"],
        _ => &[],
    }
}

fn entry_matches(entry: &str, tool: &str) -> bool {
    entry == tool || categories_of(tool).contains(&entry)
}

/// Reject list entries that name neither a category nor a tool: a typo in a
/// safety list must fail loudly at startup, not silently match nothing.
pub fn validate_policy_entries(entries: &[String], what: &str) -> Result<(), String> {
    for e in entries {
        if !ACTION_CATEGORIES.contains(&e.as_str()) && !POLICY_TOOLS.contains(&e.as_str()) {
            return Err(format!(
                "{what}: unknown action `{e}`. Categories: {}. Or name a tool directly (e.g. `eval_js`).",
                ACTION_CATEGORIES.join(", ")
            ));
        }
    }
    Ok(())
}

/// A static action policy (`--action-policy <file>`):
/// `{"default": "allow", "deny": ["eval", "file_write"]}` or the restrictive
/// `{"default": "deny", "allow": ["navigate", "snapshot", "click", "get"]}`.
/// `deny` always wins over `allow`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionPolicy {
    pub default_deny: bool,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

impl ActionPolicy {
    pub fn parse_json(text: &str, source: &str) -> Result<Self, String> {
        let v: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| format!("{source}: invalid JSON: {e}"))?;
        let obj = v
            .as_object()
            .ok_or_else(|| format!("{source}: policy must be a JSON object"))?;
        for k in obj.keys() {
            if !matches!(k.as_str(), "default" | "allow" | "deny") {
                return Err(format!(
                    "{source}: unknown key `{k}` (allowed: default, allow, deny)"
                ));
            }
        }
        let default_deny = match obj.get("default") {
            None => false,
            Some(serde_json::Value::String(s)) if s == "allow" => false,
            Some(serde_json::Value::String(s)) if s == "deny" => true,
            Some(other) => {
                return Err(format!(
                    "{source}: \"default\" must be \"allow\" or \"deny\", got {other}"
                ))
            }
        };
        let list = |key: &str| -> Result<Vec<String>, String> {
            match obj.get(key) {
                None => Ok(Vec::new()),
                Some(serde_json::Value::Array(a)) => a
                    .iter()
                    .map(|x| {
                        x.as_str().map(str::to_string).ok_or_else(|| {
                            format!("{source}: \"{key}\" must be an array of strings")
                        })
                    })
                    .collect(),
                Some(_) => Err(format!("{source}: \"{key}\" must be an array of strings")),
            }
        };
        let allow = list("allow")?;
        let deny = list("deny")?;
        validate_policy_entries(&allow, &format!("{source} \"allow\""))?;
        validate_policy_entries(&deny, &format!("{source} \"deny\""))?;
        Ok(Self {
            default_deny,
            allow,
            deny,
        })
    }

    /// Why this tool is denied, if it is.
    fn denial(&self, tool: &str) -> Option<String> {
        if let Some(e) = self.deny.iter().find(|e| entry_matches(e, tool)) {
            return Some(format!(
                "blocked by --action-policy: `{tool}` matches denied action `{e}`"
            ));
        }
        if self.default_deny && !self.allow.iter().any(|e| entry_matches(e, tool)) {
            return Some(format!(
                "blocked by --action-policy: `{tool}` is not in the allow list (default is deny)"
            ));
        }
        None
    }

    fn describe(&self) -> String {
        format!(
            "default {}, allow [{}], deny [{}]",
            if self.default_deny { "deny" } else { "allow" },
            self.allow.join(", "),
            self.deny.join(", ")
        )
    }
}

#[derive(Clone, Debug, Default)]
pub struct GuardConfig {
    /// Allowed origins/hosts. Empty = no origin restriction.
    /// Forms: `https://example.com` (exact origin), `example.com` (host, any
    /// scheme/port), `*.example.com` (the domain and all its subdomains).
    pub allow_origins: Vec<String>,
    /// Blocked URL patterns. `*` is a wildcard; a pattern without `*` matches
    /// as a substring.
    pub deny_url_patterns: Vec<String>,
    /// Maximum number of action calls. `0` = unlimited.
    pub max_steps: usize,
    pub read_only: bool,
    /// Extra risky words, added to the built-in list.
    pub extra_risky_words: Vec<String>,
    /// Static action policy (`--action-policy`), if given.
    pub action_policy: Option<ActionPolicy>,
    /// Categories / tools needing a `guardrails_confirm` approval per use
    /// (`--confirm-actions`).
    pub confirm_actions: Vec<String>,
}

impl GuardConfig {
    /// True if any option is set, i.e. the guard would actually restrict
    /// something beyond the always-on risky-action check.
    pub fn restricts_navigation(&self) -> bool {
        !self.allow_origins.is_empty() || !self.deny_url_patterns.is_empty()
    }

    /// Startup validation of the policy lists.
    pub fn validate(&self) -> Result<(), String> {
        for entry in &self.allow_origins {
            validate_origin_entry(entry)?;
        }
        validate_policy_entries(&self.confirm_actions, "--confirm-actions")?;
        // Requiring confirmation for the confirmation tool itself could never
        // be satisfied: the approval is granted inside that very tool.
        if self
            .confirm_actions
            .iter()
            .any(|e| e == "confirm" || e == "guardrails_confirm")
        {
            return Err(
                "--confirm-actions cannot include `confirm` / `guardrails_confirm`: \
                 the approval is granted by that tool, so it could never be approved. \
                 To stop the agent approving its own actions, deny `confirm` in \
                 --action-policy and gate `guardrails_confirm` in the MCP client instead."
                    .to_string(),
            );
        }
        Ok(())
    }
}

/// One confirmation request, or the single-use approval it produced.
struct PendingConfirm {
    tool: String,
    matched: String,
    expires: Instant,
}

pub struct Guard {
    cfg: GuardConfig,
    used: AtomicUsize,
    /// Latest risky click that was blocked, awaiting `guardrails_confirm`.
    pending_risky: Mutex<Option<(String, Instant)>>,
    /// Single-use approval for that exact label, with expiry.
    approved_risky: Mutex<Option<(String, Instant)>>,
    blocked: Mutex<Vec<String>>,
    blocked_total: AtomicUsize,
    /// Latest action waiting for `guardrails_confirm` (only one at a time;
    /// a newer request replaces an older one).
    pending_confirm: Mutex<Option<PendingConfirm>>,
    /// Single-use approval for one specific tool, from `guardrails_confirm`.
    approved_confirm: Mutex<Option<PendingConfirm>>,
}

impl Guard {
    pub fn new(cfg: GuardConfig) -> Self {
        Self {
            cfg,
            used: AtomicUsize::new(0),
            pending_risky: Mutex::new(None),
            approved_risky: Mutex::new(None),
            blocked: Mutex::new(Vec::new()),
            blocked_total: AtomicUsize::new(0),
            pending_confirm: Mutex::new(None),
            approved_confirm: Mutex::new(None),
        }
    }

    pub fn config(&self) -> &GuardConfig {
        &self.cfg
    }

    // ----- navigation -----------------------------------------------------

    /// May the browser load this URL as a document?
    pub fn check_url(&self, raw: &str) -> Result<(), String> {
        self.check_url_inner(raw, true)
    }

    /// May the browser make this (sub-resource / fetch / XHR / ...) request?
    /// Like [`Self::check_url`], except inline `data:`/`blob:`/`about:` URLs
    /// are fine (they contact nobody) and `ws:`/`wss:` count as their
    /// http(s) counterparts.
    pub fn check_request_url(&self, raw: &str) -> Result<(), String> {
        self.check_url_inner(raw, false)
    }

    fn check_url_inner(&self, raw: &str, document: bool) -> Result<(), String> {
        // Blank pages are always fine.
        if raw == "about:blank" {
            return Ok(());
        }
        for pat in &self.cfg.deny_url_patterns {
            if url_pattern_matches(pat, raw) {
                return Err(format!("URL blocked by --deny-url-pattern `{pat}`: {raw}"));
            }
        }
        if !document
            && (raw.starts_with("data:") || raw.starts_with("blob:") || raw.starts_with("about:"))
        {
            return Ok(());
        }
        if self.cfg.allow_origins.is_empty() {
            return Ok(());
        }
        let parsed = Url::parse(raw).map_err(|_| format!("URL not allowed (unparseable): {raw}"))?;
        let schemes: &[&str] = if document {
            &["http", "https"]
        } else {
            &["http", "https", "ws", "wss"]
        };
        if !schemes.contains(&parsed.scheme()) {
            return Err(format!(
                "URL not allowed: scheme `{}` is not permitted when --allow-origin is set: {raw}",
                parsed.scheme()
            ));
        }
        if self
            .cfg
            .allow_origins
            .iter()
            .any(|entry| origin_entry_matches(entry, &parsed))
        {
            Ok(())
        } else {
            Err(format!(
                "URL not allowed: origin `{}` is outside --allow-origin ({})",
                parsed.origin().ascii_serialization(),
                self.cfg.allow_origins.join(", ")
            ))
        }
    }

    pub fn note_blocked(&self, url: &str) {
        self.blocked_total.fetch_add(1, Ordering::SeqCst);
        let mut b = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        // Keep a deduplicated sample: one chatty page must not flood status.
        if b.len() < 50 && !b.iter().any(|u| u == url) {
            b.push(url.to_string());
        }
    }

    // ----- action policy / confirmation -----------------------------------

    /// Policy gate for one tool call: `--action-policy` denials first, then
    /// `--confirm-actions`. A confirmation-required call does not run; it
    /// records a pending request (valid [`CONFIRM_TTL`]) that
    /// `guardrails_confirm` can approve for exactly one repeat of the same
    /// tool. Policy refusals cost no step budget (the action never ran),
    /// like `--read-only` refusals.
    /// Action-policy denial only (no confirmation state touched).
    pub fn check_denial(&self, tool: &str) -> Result<(), String> {
        if let Some(p) = &self.cfg.action_policy {
            if let Some(msg) = p.denial(tool) {
                return Err(msg);
            }
        }
        Ok(())
    }

    pub fn check_policy(&self, tool: &str) -> Result<(), String> {
        self.check_denial(tool)?;
        let Some(matched) = self
            .cfg
            .confirm_actions
            .iter()
            .find(|e| entry_matches(e, tool))
        else {
            return Ok(());
        };
        {
            let mut approved = self
                .approved_confirm
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(a) = approved.as_ref() {
                if a.tool == tool && Instant::now() < a.expires {
                    *approved = None; // single use
                    return Ok(());
                }
                if Instant::now() >= a.expires {
                    *approved = None;
                }
            }
        }
        let mut pending = self
            .pending_confirm
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *pending = Some(PendingConfirm {
            tool: tool.to_string(),
            matched: matched.clone(),
            expires: Instant::now() + CONFIRM_TTL,
        });
        Err(format!(
            "confirmation required: `{tool}` matches --confirm-actions `{matched}` and was not run. \
             If the user wants this action, call `guardrails_confirm` within {} seconds, then repeat `{tool}` exactly once.",
            CONFIRM_TTL.as_secs()
        ))
    }

    /// Approve the pending confirmation request, if any and not expired.
    /// Returns what was approved. The approval is single-use, bound to that
    /// one tool, and itself expires after [`CONFIRM_TTL`].
    pub fn approve_pending(&self) -> Option<String> {
        let mut pending = self
            .pending_confirm
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let p = pending.take()?;
        if Instant::now() >= p.expires {
            return None;
        }
        let what = format!("`{}` (--confirm-actions `{}`)", p.tool, p.matched);
        *self
            .approved_confirm
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(PendingConfirm {
            expires: Instant::now() + CONFIRM_TTL,
            ..p
        });
        Some(what)
    }

    // ----- budget / mode --------------------------------------------------

    /// Account for one action call. Returns the remaining budget
    /// (`None` = unlimited) or an error when the budget is spent or the
    /// action is not allowed in read-only mode.
    pub fn begin_action(&self, tool: &str, mutating: bool) -> Result<Option<usize>, String> {
        // Denial, read-only and budget are checked before the confirmation
        // gate so a refusal there does not burn a granted approval.
        self.check_denial(tool)?;
        if mutating && self.cfg.read_only {
            return Err(format!(
                "`{tool}` is disabled: the server runs with --read-only (navigation and reading tools still work)"
            ));
        }
        if self.cfg.max_steps > 0 && self.used.load(Ordering::SeqCst) >= self.cfg.max_steps {
            return Err(format!(
                "step budget exhausted ({} of {} actions used); stop exploring and report what you found",
                self.cfg.max_steps, self.cfg.max_steps
            ));
        }
        self.check_policy(tool)?;
        if self.cfg.max_steps == 0 {
            return Ok(None);
        }
        let used = self.used.fetch_add(1, Ordering::SeqCst) + 1;
        if used > self.cfg.max_steps {
            // Do not let the counter run away.
            self.used.store(self.cfg.max_steps, Ordering::SeqCst);
            return Err(format!(
                "step budget exhausted ({} of {} actions used); stop exploring and report what you found",
                self.cfg.max_steps, self.cfg.max_steps
            ));
        }
        Ok(Some(self.cfg.max_steps - used))
    }

    pub fn remaining(&self) -> Option<usize> {
        if self.cfg.max_steps == 0 {
            None
        } else {
            Some(self.cfg.max_steps.saturating_sub(self.used.load(Ordering::SeqCst)))
        }
    }

    // ----- risky actions --------------------------------------------------

    pub fn risky_match(&self, label: &str) -> Option<String> {
        let l = label.to_lowercase();
        DEFAULT_RISKY_WORDS
            .iter()
            .map(|s| s.to_string())
            .chain(self.cfg.extra_risky_words.iter().map(|s| s.to_lowercase()))
            .find(|w| !w.is_empty() && l.contains(w.as_str()))
    }

    /// Refuse a click on a risky-looking element unless a single-use
    /// approval for that exact label is pending (consumed by this call).
    /// A blocked click is remembered so `guardrails_confirm` can approve
    /// that specific click — approvals cannot be obtained in advance.
    pub fn check_click_label(&self, label: &str) -> Result<(), String> {
        match self.risky_match(label) {
            None => Ok(()),
            Some(word) => {
                let label = label.trim().to_string();
                {
                    let mut approved = self
                        .approved_risky
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some((approved_label, expires)) = approved.as_ref() {
                        if *approved_label == label && Instant::now() < *expires {
                            *approved = None;
                            return Ok(());
                        }
                        if Instant::now() >= *expires {
                            *approved = None;
                        }
                    }
                }
                *self.pending_risky.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((label.clone(), Instant::now() + CONFIRM_TTL));
                Err(format!(
                    "blocked: \"{label}\" looks destructive (matched `{word}`). If this is intended, call `guardrails_confirm` within {} seconds and then repeat the click.",
                    CONFIRM_TTL.as_secs()
                ))
            }
        }
    }

    /// Approve the currently blocked risky click, if any and not expired.
    /// Returns its label. With nothing blocked, approves nothing.
    pub fn approve_risky(&self) -> Option<String> {
        let (label, expires) = self
            .pending_risky
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        if Instant::now() >= expires {
            return None;
        }
        *self.approved_risky.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((label.clone(), Instant::now() + CONFIRM_TTL));
        Some(label)
    }

    pub fn status_text(&self) -> String {
        let c = &self.cfg;
        let list = |v: &Vec<String>| {
            if v.is_empty() {
                "(none)".to_string()
            } else {
                v.join(", ")
            }
        };
        let blocked = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        format!(
            "allow-origin: {}\ndeny-url-pattern: {}\nread-only: {}\naction-policy: {}\nconfirm-actions: {}\nsteps: {}\nrisky-action check: on (+{} custom words)\nblocked requests: {}{}",
            list(&c.allow_origins),
            list(&c.deny_url_patterns),
            c.read_only,
            match &c.action_policy {
                Some(p) => p.describe(),
                None => "(none)".to_string(),
            },
            list(&c.confirm_actions),
            match self.remaining() {
                Some(r) => format!("{r} remaining of {}", c.max_steps),
                None => "unlimited".to_string(),
            },
            c.extra_risky_words.len(),
            self.blocked_total.load(Ordering::SeqCst),
            if blocked.is_empty() {
                String::new()
            } else {
                format!(" ({})", blocked.join(", "))
            }
        )
    }
}

impl BrowserManager {
    /// Everything a human would read on the first element matching `selector`
    /// (visible text plus a few identifying attributes), for risk checks.
    pub async fn element_label(&self, selector: &str) -> Result<String> {
        let selector = selector.to_string();
        self.with_page(|page| async move {
            let el = page.find_element(selector.as_str()).await?;
            let mut parts: Vec<String> = Vec::new();
            if let Ok(Some(t)) = el.inner_text().await {
                parts.push(t);
            }
            for attr in ["aria-label", "value", "title", "name", "id"] {
                if let Ok(Some(v)) = el.attribute(attr).await {
                    parts.push(v);
                }
            }
            Ok(parts.join(" "))
        })
        .await
    }
}

/// `*` wildcard match; without `*` it is a substring test.
pub fn url_pattern_matches(pattern: &str, url: &str) -> bool {
    if !pattern.contains('*') {
        return url.contains(pattern);
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut pos = 0usize;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            if !url.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if i == parts.len() - 1 {
            // Last literal piece must anchor at the end.
            return url.len() >= pos + part.len() && url.ends_with(part);
        } else {
            match url[pos..].find(part) {
                Some(idx) => pos += idx + part.len(),
                None => return false,
            }
        }
    }
    true
}

/// Reject `--allow-origin` entries that could never match (or would match
/// more than they look like): a typo in a safety list must fail loudly.
pub fn validate_origin_entry(entry: &str) -> Result<(), String> {
    let e = entry.trim();
    let bad = |why: &str| {
        Err(format!(
            "--allow-origin `{entry}`: {why}. Forms: `https://app.test` (exact origin),              `app.test` (host, any scheme/port), `*.app.test` (domain + subdomains)."
        ))
    };
    if e.is_empty() {
        return bad("empty entry");
    }
    if e.contains("://") {
        let u = Url::parse(e).map_err(|_| bad("not a valid URL").unwrap_err())?;
        if !matches!(u.scheme(), "http" | "https" | "ws" | "wss") {
            return bad("scheme must be http/https/ws/wss");
        }
        if u.host_str().is_none() {
            return bad("missing host");
        }
        if u.path() != "/" && !u.path().is_empty() {
            return bad("path is not part of an origin and would be ignored");
        }
        if u.query().is_some() || u.fragment().is_some() {
            return bad("query/fragment are not part of an origin");
        }
        return Ok(());
    }
    let host = e.strip_prefix("*.").unwrap_or(e);
    if host.contains(':') {
        return bad("host form cannot carry a port (use the exact-origin form)");
    }
    if host.contains('/') || host.contains('*') || host.contains(char::is_whitespace) {
        return bad("not a host name");
    }
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return bad("not a host name");
    }
    Ok(())
}

fn origin_entry_matches(entry: &str, url: &Url) -> bool {
    let entry = entry.trim();
    let host = match url.host_str() {
        Some(h) => h.to_lowercase(),
        None => return false,
    };
    if entry.contains("://") {
        // Exact origin (scheme + host + port), with ws/wss counting as
        // http/https so `https://app.test` also fences `wss://app.test`.
        let norm = |u: &Url| {
            let scheme = match u.scheme() {
                "ws" => "http",
                "wss" => "https",
                other => other,
            };
            let port = u
                .port()
                .or(match scheme {
                    "http" => Some(80),
                    "https" => Some(443),
                    _ => None,
                })
                .unwrap_or(0);
            (
                scheme.to_string(),
                u.host_str().unwrap_or_default().to_lowercase(),
                port,
            )
        };
        return Url::parse(entry).map(|e| norm(&e) == norm(url)).unwrap_or(false);
    }
    if let Some(base) = entry.strip_prefix("*.") {
        let base = base.to_lowercase();
        return host == base || host.ends_with(&format!(".{base}"));
    }
    host == entry.to_lowercase()
}

/// Guard script injected before any page script runs, covering the
/// channels the `Fetch` domain cannot pause: WebSocket, EventSource and
/// `navigator.sendBeacon` are wrapped with the same allow/deny rules,
/// WebRTC is disabled outright (its ICE/STUN traffic never passes through
/// request interception), and service-worker registration is refused
/// (a service worker's fetches run on its own target, outside this page's
/// interception).
///
/// Workers get the same treatment: `Worker`/`SharedWorker` are wrapped so
/// the worker script runs behind a guard prelude (its own WebSocket/
/// EventSource wrappers) before the original script loads via
/// `importScripts` (classic) or dynamic `import` (module). Without this,
/// a worker's WebSocket would bypass the fence entirely — `Fetch` cannot
/// pause a WebSocket handshake and the page guard script does not run
/// inside workers. If the page CSP forbids `blob:` workers the wrapped
/// worker fails to start (fail-closed) instead of running unguarded.
///
/// The wrappers are installed non-configurable so page script cannot
/// simply restore the originals; this is still best-effort — a page that
/// can run arbitrary script (e.g. via an allowed `eval_js`) is inside the
/// trust boundary. Deny the `eval` category in `--action-policy` for the
/// strictest fence.
pub fn guard_script(cfg: &GuardConfig) -> String {
    let allow = serde_json::to_string(&cfg.allow_origins).unwrap_or_else(|_| "[]".into());
    let deny = serde_json::to_string(&cfg.deny_url_patterns).unwrap_or_else(|_| "[]".into());
    GUARD_SCRIPT_TEMPLATE
        .replace("__ALLOW__", &allow)
        .replace("__DENY__", &deny)
}

/// Page guard script. `__ALLOW__`/`__DENY__` are replaced with JSON arrays.
/// `__guardPrelude` is a self-contained function: its source is serialised
/// into wrapped worker scripts, where it installs the same wrappers in the
/// worker global (and re-wraps nested workers). It must not reference
/// anything outside itself.
const GUARD_SCRIPT_TEMPLATE: &str = r#"(() => {
  const ALLOW = __ALLOW__, DENY = __DENY__;

  const __guardPrelude = function __guardPrelude(ALLOW, DENY, BASE) {
    const pat = (p, url) => {
      if (!p.includes('*')) return url.includes(p);
      const parts = p.split('*'); let pos = 0;
      for (let i = 0; i < parts.length; i++) {
        const part = parts[i]; if (!part) continue;
        if (i === 0) { if (!url.startsWith(part)) return false; pos = part.length; }
        else if (i === parts.length - 1) return url.length >= pos + part.length && url.endsWith(part);
        else { const idx = url.indexOf(part, pos); if (idx < 0) return false; pos = idx + part.length; }
      }
      return true;
    };
    const entryMatches = (entry, u) => {
      entry = entry.trim();
      const host = u.hostname.toLowerCase();
      if (entry.includes('://')) {
        let e; try { e = new URL(entry); } catch { return false; }
        const norm = x => [x.protocol === 'ws:' ? 'http:' : x.protocol === 'wss:' ? 'https:' : x.protocol,
                           x.hostname.toLowerCase(),
                           x.port || (x.protocol === 'https:' || x.protocol === 'wss:' ? '443' : '80')].join('|');
        return norm(e) === norm(u);
      }
      if (entry.startsWith('*.')) {
        const base = entry.slice(2).toLowerCase();
        return host === base || host.endsWith('.' + base);
      }
      return host === entry.toLowerCase();
    };
    const allowed = raw => {
      let u; try { u = new URL(raw, BASE); } catch { return false; }
      for (const p of DENY) if (pat(p, u.href)) return false;
      if (['data:', 'blob:', 'about:'].includes(u.protocol)) return true;
      if (!ALLOW.length) return true;
      if (!['http:', 'https:', 'ws:', 'wss:'].includes(u.protocol)) return false;
      return ALLOW.some(e => entryMatches(e, u));
    };
    const blocked = what => new DOMException(
      'blocked by chromium-mcp guardrails (--allow-origin/--deny-url-pattern): ' + what, 'SecurityError');
    const lock = (obj, key, value) => {
      try { Object.defineProperty(obj, key, { value, writable: false, configurable: false }); }
      catch { try { obj[key] = value; } catch {} }
    };
    const G = typeof window !== 'undefined' ? window : self;
    const NativeWS = G.WebSocket;
    if (NativeWS) {
      const GuardedWS = function (url, protocols) {
        if (!allowed(url)) throw blocked('WebSocket ' + url);
        return protocols !== undefined ? new NativeWS(url, protocols) : new NativeWS(url);
      };
      GuardedWS.prototype = NativeWS.prototype;
      for (const k of ['CONNECTING', 'OPEN', 'CLOSING', 'CLOSED']) GuardedWS[k] = NativeWS[k];
      lock(G, 'WebSocket', GuardedWS);
    }
    const NativeES = G.EventSource;
    if (NativeES) {
      const GuardedES = function (url, init) {
        if (!allowed(url)) throw blocked('EventSource ' + url);
        return new NativeES(url, init);
      };
      GuardedES.prototype = NativeES.prototype;
      for (const k of ['CONNECTING', 'OPEN', 'CLOSED']) GuardedES[k] = NativeES[k];
      lock(G, 'EventSource', GuardedES);
    }
    const NoRTC = function () { throw blocked('WebRTC is disabled while --allow-origin/--deny-url-pattern is set'); };
    lock(G, 'RTCPeerConnection', NoRTC);
    lock(G, 'webkitRTCPeerConnection', NoRTC);

    // Wrap Worker/SharedWorker so the guard prelude runs inside every
    // worker before its own script. The wrapper is a blob: script; the
    // original loads via importScripts (classic) or dynamic import
    // (module). Relative URLs in the original worker would resolve
    // against the blob, so fetch/XHR/importScripts are shimmed back to
    // the original script URL (BASE) when running inside a worker.
    const preludeSrc = __guardPrelude.toString();
    const wrapCache = new Map();
    const wrapWorkerCtor = NativeCtor => {
      if (!NativeCtor) return NativeCtor;
      const Guarded = function (url, options) {
        const abs = new URL(url, BASE).href;
        const type = (options && options.type) || 'classic';
        const cacheKey = abs + '|' + type;
        let blobUrl = wrapCache.get(cacheKey);
        if (!blobUrl) {
          const call = '(' + preludeSrc + ')(' + JSON.stringify(ALLOW) + ','
            + JSON.stringify(DENY) + ',' + JSON.stringify(abs) + ');\n';
          let code;
          if (abs.startsWith('data:')) {
            const comma = abs.indexOf(',');
            const meta = abs.slice(5, comma);
            const body = abs.slice(comma + 1);
            const source = meta.endsWith(';base64') ? atob(body) : decodeURIComponent(body);
            code = call + source;
          } else if (type === 'module') {
            code = call + 'await import(' + JSON.stringify(abs) + ');\n';
          } else {
            code = call + 'importScripts(' + JSON.stringify(abs) + ');\n';
          }
          blobUrl = URL.createObjectURL(new Blob([code], { type: 'text/javascript' }));
          wrapCache.set(cacheKey, blobUrl);
        }
        return new NativeCtor(blobUrl, options);
      };
      Guarded.prototype = NativeCtor.prototype;
      return Guarded;
    };
    if (G.Worker) lock(G, 'Worker', wrapWorkerCtor(G.Worker));
    if (G.SharedWorker) lock(G, 'SharedWorker', wrapWorkerCtor(G.SharedWorker));

    if (typeof window !== 'undefined') {
      // Popup navigations: the new tab gets hooks from the target
      // watcher, but its first request can race that attach, so block
      // off-list window.open / target=_blank navigations in the opener.
      const nativeOpen = window.open.bind(window);
      lock(window, 'open', function (url, ...rest) {
        if (url && !allowed(url)) return null;
        return nativeOpen(url, ...rest);
      });
      const guardBlank = e => {
        const a = e.target && e.target.closest ? e.target.closest('a[target], form[target]') : null;
        if (!a) return;
        const target = (a.getAttribute('target') || '').toLowerCase();
        if (target !== '_blank' && target !== '_new') return;
        const dest = a.href || a.action;
        if (dest && !allowed(dest)) { e.preventDefault(); e.stopPropagation(); }
      };
      document.addEventListener('click', guardBlank, true);
      document.addEventListener('submit', guardBlank, true);
      // preconnect/dns-prefetch produce no Fetch-visible request; drop
      // off-list ones (best-effort: the browser may already have acted
      // on links present in the initial HTML before this runs).
      const sweepLinks = root => {
        if (!root.querySelectorAll) return;
        root.querySelectorAll('link[rel~="preconnect"], link[rel~="dns-prefetch"]').forEach(l => {
          if (l.href && !allowed(l.href)) l.remove();
        });
      };
      sweepLinks(document);
      const observer = new MutationObserver(muts => {
        for (const m of muts) for (const n of m.addedNodes) {
          if (n.nodeType === 1) {
            if (n.matches && n.matches('link[rel~="preconnect"], link[rel~="dns-prefetch"]')
                && n.href && !allowed(n.href)) n.remove();
            else sweepLinks(n);
          }
        }
      });
      // At document start documentElement may not exist yet.
      if (document.documentElement) {
        observer.observe(document.documentElement, { childList: true, subtree: true });
      } else {
        document.addEventListener('DOMContentLoaded', () => {
          sweepLinks(document);
          observer.observe(document.documentElement, { childList: true, subtree: true });
        }, { once: true });
      }
    }
    if (typeof window === 'undefined') {
      // Inside a worker: restore relative-URL resolution against the
      // original script URL (the wrapper blob would otherwise be the base).
      const resolve = u => { try { return new URL(u, BASE).href; } catch { return u; } };
      const nativeFetch = G.fetch.bind(G);
      lock(G, 'fetch', function (input, init) {
        if (typeof input === 'string' || input instanceof URL) input = resolve(input);
        else if (input && typeof input.url === 'string') input = new Request(resolve(input.url), input);
        return nativeFetch(input, init);
      });
      const nativeOpen = XMLHttpRequest.prototype.open;
      XMLHttpRequest.prototype.open = function (method, url, ...rest) {
        return nativeOpen.call(this, method, resolve(url), ...rest);
      };
      const nativeImport = G.importScripts;
      if (nativeImport) {
        lock(G, 'importScripts', function (...urls) {
          return nativeImport(...urls.map(resolve));
        });
      }
    }
    return allowed;
  };

  const allowed = __guardPrelude(ALLOW, DENY, location.href);

  if (navigator.sendBeacon) {
    const nativeBeacon = navigator.sendBeacon.bind(navigator);
    try {
      Object.defineProperty(Navigator.prototype, 'sendBeacon', {
        value: function (url, data) {
          if (!allowed(url)) return false;
          return nativeBeacon(url, data);
        },
        writable: false, configurable: false,
      });
    } catch {}
  }
  // A service worker's fetches run on its own target, outside this page's
  // Fetch interception (and registering one under Fetch interception can
  // hang), so registration is refused outright while the fence is up.
  if (navigator.serviceWorker) {
    try {
      Object.defineProperty(ServiceWorkerContainer.prototype, 'register', {
        value: function () {
          return Promise.reject(new DOMException(
            'blocked by chromium-mcp guardrails (--allow-origin/--deny-url-pattern): service workers are disabled while the fence is set',
            'SecurityError'));
        },
        writable: false, configurable: false,
      });
    } catch {}
  }
})();"#;

/// Enforce the fence on every network request via the `Fetch` domain
/// (documents, sub-resources, fetch/XHR, ...), plus the injected
/// [`guard_script`] for WebSocket/EventSource/beacon/WebRTC. Only installed
/// when navigation is actually restricted, so an unrestricted guard adds
/// no interception.
pub async fn attach(page: &Page, guard: Arc<Guard>) -> Result<()> {
    if !guard.config().restricts_navigation() {
        return Ok(());
    }
    // Guard script first, so it is in place before the first navigation's
    // page scripts run. It applies to every future document on this page.
    page.evaluate_on_new_document(guard_script(guard.config()))
        .await?;
    let mut paused = page.event_listener::<EventRequestPaused>().await?;
    page.execute(
        EnableParams::builder()
            .pattern(RequestPattern::builder().url_pattern("*").build())
            .build(),
    )
    .await?;

    let page = page.clone();
    tokio::spawn(async move {
        while let Some(ev) = paused.next().await {
            // Answer each paused request in its own task: awaiting them
            // one by one would serialise every request on the page.
            let page = page.clone();
            let guard = guard.clone();
            tokio::spawn(async move {
                let id = ev.request_id.clone();
                let url = ev.request.url.clone();
                let is_document = matches!(
                    ev.resource_type,
                    chromiumoxide::cdp::browser_protocol::network::ResourceType::Document
                );
                let verdict = if is_document {
                    guard.check_url(&url)
                } else {
                    guard.check_request_url(&url)
                };
                let res = match verdict {
                    Ok(()) => page.execute(ContinueRequestParams::new(id)).await.map(|_| ()),
                    Err(reason) => {
                        tracing::warn!("guardrails blocked request: {reason}");
                        guard.note_blocked(&url);
                        page.execute(FailRequestParams::new(id, ErrorReason::Aborted))
                            .await
                            .map(|_| ())
                    }
                };
                if let Err(e) = res {
                    tracing::warn!("guardrails could not answer paused request {url}: {e}");
                }
            });
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(f: impl FnOnce(&mut GuardConfig)) -> Guard {
        let mut c = GuardConfig::default();
        f(&mut c);
        Guard::new(c)
    }

    #[test]
    fn no_restrictions_allows_everything() {
        let g = guard(|_| {});
        assert!(g.check_url("https://anything.test/x").is_ok());
        assert!(g.check_url("file:///etc/passwd").is_ok());
    }

    #[test]
    fn allow_origin_forms() {
        let g = guard(|c| {
            c.allow_origins = vec![
                "https://app.test".into(),
                "docs.test".into(),
                "*.corp.test".into(),
            ]
        });
        assert!(g.check_url("https://app.test/a?b=1").is_ok());
        assert!(g.check_url("https://app.test:443/a").is_ok()); // default port
        assert!(g.check_url("http://app.test/a").is_err()); // scheme differs
        assert!(g.check_url("https://app.test:8443/a").is_err()); // port differs
        assert!(g.check_url("http://docs.test:8080/").is_ok()); // host form: any scheme/port
        assert!(g.check_url("https://corp.test/").is_ok());
        assert!(g.check_url("https://a.b.corp.test/").is_ok());
        assert!(g.check_url("https://evilcorp.test/").is_err());
        assert!(g.check_url("https://corp.test.evil.com/").is_err());
        assert!(g.check_url("https://other.test/").is_err());
    }

    #[test]
    fn allowlist_blocks_non_http_schemes_but_not_about_blank() {
        let g = guard(|c| c.allow_origins = vec!["app.test".into()]);
        assert!(g.check_url("about:blank").is_ok());
        assert!(g.check_url("file:///etc/passwd").is_err());
        assert!(g.check_url("data:text/html,hi").is_err());
        assert!(g.check_url("javascript:alert(1)").is_err());
        assert!(g.check_url("not a url").is_err());
    }

    #[test]
    fn deny_patterns_win_over_allow() {
        let g = guard(|c| {
            c.allow_origins = vec!["app.test".into()];
            c.deny_url_patterns = vec!["/logout".into(), "https://app.test/admin/*".into()];
        });
        assert!(g.check_url("https://app.test/home").is_ok());
        assert!(g.check_url("https://app.test/logout").is_err());
        assert!(g.check_url("https://app.test/admin/users").is_err());
        assert!(g.check_url("https://app.test/administrator").is_ok());
    }

    #[test]
    fn glob_matching() {
        assert!(url_pattern_matches("logout", "https://x/logout?a=1"));
        assert!(url_pattern_matches("https://x/*", "https://x/anything"));
        assert!(url_pattern_matches("*/delete", "https://x/a/delete"));
        assert!(!url_pattern_matches("*/delete", "https://x/a/delete/more"));
        assert!(url_pattern_matches("a*b*c", "a--b--c"));
        assert!(!url_pattern_matches("a*b*c", "a--c--b"));
        assert!(url_pattern_matches("*", "whatever"));
        assert!(url_pattern_matches("https://x/*/edit", "https://x/1/edit"));
        assert!(!url_pattern_matches("https://x/*/edit", "https://x/1/view"));
    }

    #[test]
    fn step_budget_counts_down_and_stops() {
        let g = guard(|c| c.max_steps = 2);
        assert_eq!(g.begin_action("click", true), Ok(Some(1)));
        assert_eq!(g.begin_action("click", true), Ok(Some(0)));
        let e = g.begin_action("click", true).unwrap_err();
        assert!(e.contains("budget exhausted"));
        assert_eq!(g.remaining(), Some(0));
        // stays exhausted
        assert!(g.begin_action("navigate", false).is_err());
    }

    #[test]
    fn unlimited_budget() {
        let g = guard(|_| {});
        assert_eq!(g.begin_action("click", true), Ok(None));
        assert_eq!(g.remaining(), None);
    }

    #[test]
    fn read_only_blocks_mutating_actions_without_spending_budget() {
        let g = guard(|c| {
            c.read_only = true;
            c.max_steps = 5;
        });
        let e = g.begin_action("click", true).unwrap_err();
        assert!(e.contains("--read-only"));
        assert_eq!(g.remaining(), Some(5));
        assert_eq!(g.begin_action("navigate", false), Ok(Some(4)));
    }

    #[test]
    fn risky_words_default_custom_and_cjk() {
        let g = guard(|c| c.extra_risky_words = vec!["Wipe".into()]);
        assert!(g.risky_match("Delete account").is_some());
        assert!(g.risky_match("LOG OUT").is_some());
        assert!(g.risky_match("永久刪除").is_some());
        assert!(g.risky_match("Wipe data").is_some());
        assert!(g.risky_match("Next").is_none());
        assert!(g.risky_match("").is_none());
    }

    #[test]
    fn risky_click_needs_one_shot_confirmation() {
        let g = guard(|_| {});
        assert!(g.check_click_label("Next").is_ok());
        // no pre-approval: nothing blocked, nothing to approve
        assert!(g.approve_risky().is_none());
        let e = g.check_click_label("Delete account").unwrap_err();
        assert!(e.contains("guardrails_confirm"));
        assert_eq!(g.approve_risky().as_deref(), Some("Delete account"));
        // approval is bound to that label, not to any risky click
        assert!(g.check_click_label("Log out").is_err());
        assert!(g.check_click_label("Delete account").is_ok());
        // consumed: the next risky click is blocked again
        assert!(g.check_click_label("Delete account").is_err());
        // approval expires
        assert!(g.approve_risky().is_some());
        g.approved_risky.lock().unwrap().as_mut().unwrap().1 =
            Instant::now() - Duration::from_secs(1);
        assert!(g.check_click_label("Delete account").is_err());
    }

    #[test]
    fn status_text_reports_state() {
        let g = guard(|c| {
            c.allow_origins = vec!["app.test".into()];
            c.max_steps = 3;
        });
        let _ = g.begin_action("click", true);
        g.note_blocked("https://evil.test/");
        let s = g.status_text();
        assert!(s.contains("allow-origin: app.test"));
        assert!(s.contains("2 remaining of 3"));
        assert!(s.contains("https://evil.test/"));
    }

    #[test]
    fn action_policy_deny_by_category_and_tool() {
        let p = ActionPolicy::parse_json(
            r#"{"default":"allow","deny":["eval","pdf","file_write"]}"#,
            "test",
        )
        .unwrap();
        let g = guard(|c| c.action_policy = Some(p));
        assert!(g.check_policy("eval_js").is_err());
        assert!(g.check_policy("pdf").is_err());
        // screenshot writes a file, so file_write catches it too
        assert!(g.check_policy("screenshot").is_err());
        assert!(g.check_policy("save_mhtml").is_err());
        assert!(g.check_policy("click").is_ok());
        assert!(g.check_policy("snapshot").is_ok());
        let e = g.check_policy("eval_js").unwrap_err();
        assert!(e.contains("--action-policy") && e.contains("`eval`"), "{e}");
    }

    #[test]
    fn action_policy_default_deny_allow_list() {
        let p = ActionPolicy::parse_json(
            r#"{"default":"deny","allow":["navigate","snapshot","get","confirm"]}"#,
            "test",
        )
        .unwrap();
        let g = guard(|c| c.action_policy = Some(p));
        assert!(g.check_policy("navigate").is_ok());
        assert!(g.check_policy("get_text").is_ok());
        assert!(g.check_policy("guardrails_confirm").is_ok());
        assert!(g.check_policy("click").is_err());
        assert!(g.check_policy("eval_js").is_err());
        // deny wins even when the tool is also allowed
        let p = ActionPolicy::parse_json(
            r#"{"default":"deny","allow":["get"],"deny":["get_content"]}"#,
            "test",
        )
        .unwrap();
        let g = guard(|c| c.action_policy = Some(p));
        assert!(g.check_policy("get_text").is_ok());
        assert!(g.check_policy("get_content").is_err());
    }

    #[test]
    fn action_policy_parse_rejects_bad_files() {
        for bad in [
            "not json",
            r#"["eval"]"#,
            r#"{"default":"maybe"}"#,
            r#"{"deny":"eval"}"#,
            r#"{"deny":[42]}"#,
            r#"{"deny":["evla"]}"#, // typo must not silently match nothing
            r#"{"allow":["navigate"],"surprise":true}"#,
        ] {
            assert!(ActionPolicy::parse_json(bad, "test").is_err(), "{bad}");
        }
        // empty object = allow everything
        let p = ActionPolicy::parse_json("{}", "test").unwrap();
        assert!(!p.default_deny && p.allow.is_empty() && p.deny.is_empty());
    }

    #[test]
    fn confirm_actions_flow_is_single_use_and_tool_bound() {
        let g = guard(|c| c.confirm_actions = vec!["eval".into(), "file_write".into()]);
        assert!(g.check_policy("click").is_ok());
        let e = g.check_policy("eval_js").unwrap_err();
        assert!(e.contains("confirmation required"), "{e}");
        // still blocked until approved
        assert!(g.check_policy("eval_js").is_err());
        let what = g.approve_pending().expect("pending approval");
        assert!(what.contains("eval_js"), "{what}");
        // approval is bound to eval_js, not to other confirm categories
        assert!(g.check_policy("save_mhtml").is_err());
        assert!(g.check_policy("eval_js").is_ok());
        // consumed
        assert!(g.check_policy("eval_js").is_err());
    }

    #[test]
    fn confirm_request_and_approval_expire() {
        let g = guard(|c| c.confirm_actions = vec!["eval".into()]);
        assert!(g.check_policy("eval_js").is_err());
        // age the pending request past its TTL
        g.pending_confirm.lock().unwrap().as_mut().unwrap().expires =
            Instant::now() - Duration::from_secs(1);
        assert!(g.approve_pending().is_none());
        // an approval that sits unused also expires
        assert!(g.check_policy("eval_js").is_err());
        assert!(g.approve_pending().is_some());
        g.approved_confirm.lock().unwrap().as_mut().unwrap().expires =
            Instant::now() - Duration::from_secs(1);
        assert!(g.check_policy("eval_js").is_err());
    }

    #[test]
    fn confirm_validation_rejects_self_confirmation_and_typos() {
        let c = GuardConfig {
            confirm_actions: vec!["confirm".into()],
            ..Default::default()
        };
        assert!(c.validate().is_err());
        let c = GuardConfig {
            confirm_actions: vec!["guardrails_confirm".into()],
            ..Default::default()
        };
        assert!(c.validate().is_err());
        let c = GuardConfig {
            confirm_actions: vec!["evla".into()],
            ..Default::default()
        };
        assert!(c.validate().is_err());
        let c = GuardConfig {
            confirm_actions: vec!["eval".into(), "save_mhtml".into()],
            ..Default::default()
        };
        assert!(c.validate().is_ok());
    }

    #[test]
    fn policy_refusals_cost_no_steps() {
        let g = guard(|c| {
            c.max_steps = 2;
            c.confirm_actions = vec!["eval".into()];
            c.action_policy = Some(
                ActionPolicy::parse_json(r#"{"deny":["click"]}"#, "test").unwrap(),
            );
        });
        assert!(g.begin_action("click", true).is_err());
        assert!(g.begin_action("eval_js", true).is_err());
        assert_eq!(g.remaining(), Some(2));
    }

    #[test]
    fn request_url_fence_covers_subresources() {
        let g = guard(|c| {
            c.allow_origins = vec!["https://app.test".into(), "*.corp.test".into()];
            c.deny_url_patterns = vec!["/track".into()];
        });
        // same-origin sub-resources and fetch are fine
        assert!(g.check_request_url("https://app.test/api/x").is_ok());
        assert!(g.check_request_url("https://cdn.corp.test/lib.js").is_ok());
        // off-list sub-resources / fetch / XHR are blocked
        assert!(g.check_request_url("https://evil.test/pixel.gif").is_err());
        assert!(g.check_request_url("http://app.test/api").is_err()); // scheme differs
        // deny patterns apply to requests too, not just documents
        assert!(g.check_request_url("https://app.test/track?x=1").is_err());
        // inline URLs contact nobody
        assert!(g.check_request_url("data:image/png;base64,AAAA").is_ok());
        assert!(g.check_request_url("blob:https://app.test/1234").is_ok());
        assert!(g.check_request_url("about:blank").is_ok());
        // ws/wss count as http/https for exact-origin entries
        assert!(g.check_request_url("wss://app.test/socket").is_ok());
        assert!(g.check_request_url("ws://app.test/socket").is_err());
        assert!(g.check_request_url("wss://evil.test/socket").is_err());
        // documents stay stricter: no data:/blob: navigation
        assert!(g.check_url("data:text/html,hi").is_err());
        assert!(g.check_url("blob:https://app.test/1234").is_err());
    }

    #[test]
    fn request_fence_deny_only_mode() {
        // No allow-list: only deny patterns restrict requests.
        let g = guard(|c| c.deny_url_patterns = vec!["analytics".into()]);
        assert!(g.check_request_url("https://anything.test/app.js").is_ok());
        assert!(g.check_request_url("https://anything.test/analytics.js").is_err());
        assert!(g.check_request_url("file:///etc/passwd").is_ok());
    }

    #[test]
    fn guard_script_embeds_rules_and_wrappers() {
        let cfg = GuardConfig {
            allow_origins: vec!["app.test".into()],
            deny_url_patterns: vec!["/logout".into()],
            ..Default::default()
        };
        let js = guard_script(&cfg);
        assert!(js.contains(r#"const ALLOW = ["app.test"], DENY = ["/logout"];"#), "{js}");
        for needle in [
            "WebSocket",
            "EventSource",
            "sendBeacon",
            "RTCPeerConnection",
            "__guardPrelude",
            "SharedWorker",
            "importScripts",
        ] {
            assert!(js.contains(needle), "missing {needle}");
        }
        // entries are JSON-escaped, so a quote in a pattern cannot break out
        let cfg = GuardConfig {
            deny_url_patterns: vec![r#""; evil();//"#.into()],
            ..Default::default()
        };
        let js = guard_script(&cfg);
        assert!(js.contains(r#"\"; evil();//"#), "{js}");
    }

    #[test]
    fn blocked_tracking_counts_total_and_dedupes_sample() {
        let g = guard(|_| {});
        g.note_blocked("https://evil.test/a");
        g.note_blocked("https://evil.test/a");
        g.note_blocked("https://evil.test/b");
        let s = g.status_text();
        assert!(s.contains("blocked requests: 3"), "{s}");
        assert_eq!(s.matches("https://evil.test/a").count(), 1, "{s}");
    }

    #[test]
    fn allow_origin_entries_are_validated() {
        for ok in [
            "https://app.test",
            "https://app.test:8443",
            "wss://app.test",
            "app.test",
            "*.corp.test",
            "127.0.0.1",
        ] {
            assert!(validate_origin_entry(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "app.test:8080",
            "*.test:8080",
            "https://app.test/some/path",
            "https://app.test/?x=1",
            "ftp://app.test",
            "https://",
            "app test",
            "*.app.test/path",
            ".app.test",
        ] {
            assert!(validate_origin_entry(bad).is_err(), "{bad}");
        }
        let c = GuardConfig {
            allow_origins: vec!["app.test:8080".into()],
            ..Default::default()
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn deny_patterns_apply_to_inline_schemes() {
        let g = guard(|c| c.deny_url_patterns = vec!["blob:".into(), "data:text".into()]);
        assert!(g.check_request_url("blob:https://app.test/1234").is_err());
        assert!(g.check_request_url("data:text/html,hi").is_err());
        assert!(g.check_request_url("data:image/png;base64,AAAA").is_ok());
    }

    #[test]
    fn confirm_approval_not_burned_by_read_only_or_budget() {
        // read-only refusal happens before the approval is consumed
        let g = guard(|c| {
            c.read_only = true;
            c.confirm_actions = vec!["eval".into()];
        });
        assert!(g.begin_action("eval_js", true).is_err()); // read-only, no pending created
        // budget exhaustion likewise
        let g = guard(|c| {
            c.max_steps = 1;
            c.confirm_actions = vec!["click".into()];
        });
        assert!(g.begin_action("navigate", false).is_ok());
        let e = g.begin_action("click", true).unwrap_err();
        assert!(e.contains("budget exhausted"), "{e}");
        // no confirmation was requested/consumed for the refused call
        assert!(g.approve_pending().is_none());
    }

    #[test]
    fn explore_is_file_write_category() {
        let p = ActionPolicy::parse_json(r#"{"deny":["file_write"]}"#, "test").unwrap();
        let g = guard(|c| c.action_policy = Some(p));
        assert!(g.check_policy("explore").is_err());
        assert!(g.check_policy("explore_get").is_ok());
    }

    #[test]
    fn restricts_navigation_flag() {
        assert!(!GuardConfig::default().restricts_navigation());
        let c = GuardConfig {
            deny_url_patterns: vec!["x".into()],
            ..Default::default()
        };
        assert!(c.restricts_navigation());
    }
}
