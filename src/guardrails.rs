//! Guardrails (feature: `guardrails`).
//!
//! Keeps autonomous exploration inside a box:
//!
//! * `--allow-origin` / `--deny-url-pattern`: where the browser may navigate.
//!   Enforced on the `navigate` tool *and* on every document request (clicks,
//!   redirects, `location = ...`, iframes) through the CDP `Fetch` domain.
//! * `--max-steps`: a budget of state-changing tool calls; the remaining count
//!   is appended to each action's output.
//! * `--read-only`: no clicking, typing, `eval_js` or WebMCP calls.
//! * A risky-action check: clicking something whose label looks destructive
//!   (delete, log out, pay, ...) is refused until a human-visible
//!   `guardrails_confirm` call approves that single action.
//!
//! [`Guard`] is plain state with no CDP dependency, so every rule is unit
//! tested. [`attach`] adds the network-level enforcement.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams, RequestPattern,
};
use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, ResourceType};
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
}

impl GuardConfig {
    /// True if any option is set, i.e. the guard would actually restrict
    /// something beyond the always-on risky-action check.
    pub fn restricts_navigation(&self) -> bool {
        !self.allow_origins.is_empty() || !self.deny_url_patterns.is_empty()
    }
}

pub struct Guard {
    cfg: GuardConfig,
    used: AtomicUsize,
    approved_once: AtomicBool,
    blocked: Mutex<Vec<String>>,
}

impl Guard {
    pub fn new(cfg: GuardConfig) -> Self {
        Self {
            cfg,
            used: AtomicUsize::new(0),
            approved_once: AtomicBool::new(false),
            blocked: Mutex::new(Vec::new()),
        }
    }

    pub fn config(&self) -> &GuardConfig {
        &self.cfg
    }

    // ----- navigation -----------------------------------------------------

    /// May the browser load this URL as a document?
    pub fn check_url(&self, raw: &str) -> Result<(), String> {
        // Blank pages are always fine.
        if raw == "about:blank" {
            return Ok(());
        }
        for pat in &self.cfg.deny_url_patterns {
            if url_pattern_matches(pat, raw) {
                return Err(format!("URL blocked by --deny-url-pattern `{pat}`: {raw}"));
            }
        }
        if self.cfg.allow_origins.is_empty() {
            return Ok(());
        }
        let parsed = Url::parse(raw).map_err(|_| format!("URL not allowed (unparseable): {raw}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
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
        let mut b = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        if b.len() < 50 {
            b.push(url.to_string());
        }
    }

    // ----- budget / mode --------------------------------------------------

    /// Account for one action call. Returns the remaining budget
    /// (`None` = unlimited) or an error when the budget is spent or the
    /// action is not allowed in read-only mode.
    pub fn begin_action(&self, tool: &str, mutating: bool) -> Result<Option<usize>, String> {
        if mutating && self.cfg.read_only {
            return Err(format!(
                "`{tool}` is disabled: the server runs with --read-only (navigation and reading tools still work)"
            ));
        }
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

    /// Refuse a click on a risky-looking element unless a single-use approval
    /// is pending (which this call then consumes).
    pub fn check_click_label(&self, label: &str) -> Result<(), String> {
        match self.risky_match(label) {
            None => Ok(()),
            Some(word) => {
                if self.approved_once.swap(false, Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(format!(
                        "blocked: \"{}\" looks destructive (matched `{word}`). If this is intended, call `guardrails_confirm` and then repeat the click.",
                        label.trim()
                    ))
                }
            }
        }
    }

    pub fn approve_once(&self) {
        self.approved_once.store(true, Ordering::SeqCst);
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
            "allow-origin: {}\ndeny-url-pattern: {}\nread-only: {}\nsteps: {}\nrisky-action check: on (+{} custom words)\nblocked navigations: {}{}",
            list(&c.allow_origins),
            list(&c.deny_url_patterns),
            c.read_only,
            match self.remaining() {
                Some(r) => format!("{r} remaining of {}", c.max_steps),
                None => "unlimited".to_string(),
            },
            c.extra_risky_words.len(),
            blocked.len(),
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

fn origin_entry_matches(entry: &str, url: &Url) -> bool {
    let entry = entry.trim();
    let host = match url.host_str() {
        Some(h) => h.to_lowercase(),
        None => return false,
    };
    if entry.contains("://") {
        // Exact origin (scheme + host + port).
        return Url::parse(entry)
            .map(|e| e.origin() == url.origin())
            .unwrap_or(false);
    }
    if let Some(base) = entry.strip_prefix("*.") {
        let base = base.to_lowercase();
        return host == base || host.ends_with(&format!(".{base}"));
    }
    host == entry.to_lowercase()
}

/// Enforce the navigation policy for every document request (main frame and
/// iframes) via the `Fetch` domain. Only installed when navigation is
/// actually restricted, so an unrestricted guard adds no interception.
pub async fn attach(page: &Page, guard: Arc<Guard>) -> Result<()> {
    if !guard.config().restricts_navigation() {
        return Ok(());
    }
    let mut paused = page.event_listener::<EventRequestPaused>().await?;
    page.execute(
        EnableParams::builder()
            .pattern(
                RequestPattern::builder()
                    .url_pattern("*")
                    .resource_type(ResourceType::Document)
                    .build(),
            )
            .build(),
    )
    .await?;

    let page = page.clone();
    tokio::spawn(async move {
        while let Some(ev) = paused.next().await {
            let id = ev.request_id.clone();
            let url = ev.request.url.clone();
            let res = match guard.check_url(&url) {
                Ok(()) => page.execute(ContinueRequestParams::new(id)).await.map(|_| ()),
                Err(reason) => {
                    tracing::warn!("guardrails blocked document request: {reason}");
                    guard.note_blocked(&url);
                    page.execute(FailRequestParams::new(id, ErrorReason::Aborted))
                        .await
                        .map(|_| ())
                }
            };
            if let Err(e) = res {
                tracing::warn!("guardrails could not answer paused request {url}: {e}");
            }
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
        let e = g.check_click_label("Delete account").unwrap_err();
        assert!(e.contains("guardrails_confirm"));
        g.approve_once();
        assert!(g.check_click_label("Delete account").is_ok());
        // consumed: the next risky click is blocked again
        assert!(g.check_click_label("Delete account").is_err());
        // approval is not consumed by harmless clicks
        g.approve_once();
        assert!(g.check_click_label("Next").is_ok());
        assert!(g.check_click_label("Log out").is_ok());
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
    fn restricts_navigation_flag() {
        assert!(!GuardConfig::default().restricts_navigation());
        let c = GuardConfig {
            deny_url_patterns: vec!["x".into()],
            ..Default::default()
        };
        assert!(c.restricts_navigation());
    }
}
