//! Network monitoring (feature: `network`).
//!
//! Records XHR/fetch (and optionally other) requests in a bounded ring buffer
//! so an agent can see *which API a button calls and with what payload* instead
//! of inferring it from UI changes.
//!
//! [`NetLog`] is pure state (unit-tested); [`attach`] wires it to CDP events.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chromiumoxide::cdp::browser_protocol::network::{
    EnableParams, GetResponseBodyParams, RequestId, EventLoadingFailed, EventLoadingFinished, EventRequestWillBeSent,
    EventResponseReceived,
};
use chromiumoxide::Page;
use futures::StreamExt;

use crate::browser::BrowserManager;
use crate::snapshot::UNTRUSTED_BANNER;

/// Entries kept in the ring buffer.
const CAPACITY: usize = 500;
/// Events that arrive before their request are kept (up to this many).
const EARLY_CAPACITY: usize = 200;
/// Request bodies longer than this are cut when stored.
const MAX_STORED_BODY: usize = 4_000;

#[derive(Clone, Debug)]
pub struct NetEntry {
    pub seq: u64,
    pub request_id: String,
    pub method: String,
    pub url: String,
    pub resource_type: String,
    pub status: Option<i64>,
    pub mime: Option<String>,
    pub req_body: Option<String>,
    pub size: Option<u64>,
    pub error: Option<String>,
    pub ms: Option<u64>,
    started: Instant,
}

impl NetEntry {
    fn is_error(&self) -> bool {
        self.error.is_some() || self.status.map(|s| s >= 400).unwrap_or(false)
    }
}

#[derive(Clone, Debug)]
pub struct NetFilter {
    /// Lower-case resource type names (`xhr`, `fetch`, `document`, ...).
    /// Empty = every type.
    pub types: Vec<String>,
    pub url_contains: Option<String>,
    pub only_errors: bool,
    /// Only entries with `seq` greater than this.
    pub after_seq: Option<u64>,
    /// Keep at most this many (the most recent ones).
    pub limit: usize,
}

impl Default for NetFilter {
    fn default() -> Self {
        Self {
            types: vec!["xhr".into(), "fetch".into()],
            url_contains: None,
            only_errors: false,
            after_seq: None,
            limit: 30,
        }
    }
}

impl NetFilter {
    /// Parse a user supplied list of types. `None` → XHR + Fetch; a list that
    /// contains `all` → every type.
    pub fn types_from(list: Option<Vec<String>>) -> Vec<String> {
        match list {
            None => vec!["xhr".into(), "fetch".into()],
            Some(l) => {
                let l: Vec<String> = l.into_iter().map(|s| s.trim().to_lowercase()).collect();
                if l.iter().any(|s| s == "all") {
                    Vec::new()
                } else {
                    l
                }
            }
        }
    }

    fn matches(&self, e: &NetEntry) -> bool {
        if let Some(a) = self.after_seq {
            if e.seq <= a {
                return false;
            }
        }
        if !self.types.is_empty() && !self.types.contains(&e.resource_type.to_lowercase()) {
            return false;
        }
        if let Some(sub) = &self.url_contains {
            if !e.url.contains(sub.as_str()) {
                return false;
            }
        }
        if self.only_errors && !e.is_error() {
            return false;
        }
        true
    }
}

struct Inner {
    entries: VecDeque<NetEntry>,
    next_seq: u64,
    /// `seq` of the newest entry returned by the last `since_last_call` query.
    cursor: u64,
    /// When the last request event (start / response / finish / fail) arrived.
    last_event: Instant,
    /// Response / finish / failure events that were handled before the
    /// matching `requestWillBeSent` (see `Early`).
    early: HashMap<String, Early>,
    early_order: VecDeque<String>,
}

/// What an event that overtook its request carried.
#[derive(Default)]
struct Early {
    status: Option<(i64, String)>,
    size: Option<f64>,
    error: Option<String>,
}

impl Inner {
    fn stash(&mut self, request_id: &str, f: impl FnOnce(&mut Early)) {
        if !self.early.contains_key(request_id) {
            self.early_order.push_back(request_id.to_string());
            while self.early_order.len() > EARLY_CAPACITY {
                if let Some(old) = self.early_order.pop_front() {
                    self.early.remove(&old);
                }
            }
        }
        f(self.early.entry(request_id.to_string()).or_default());
    }
}

pub struct NetLog {
    inner: Mutex<Inner>,
}

impl Default for NetLog {
    fn default() -> Self {
        Self::new()
    }
}

impl NetLog {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                entries: VecDeque::new(),
                next_seq: 1,
                cursor: 0,
                last_event: Instant::now(),
                early: HashMap::new(),
                early_order: VecDeque::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A poisoned lock only means a panic elsewhere; the data is still fine.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn on_request(
        &self,
        request_id: &str,
        method: &str,
        url: &str,
        resource_type: &str,
        body: Option<String>,
    ) {
        let mut g = self.lock();
        g.last_event = Instant::now();
        let seq = g.next_seq;
        g.next_seq += 1;
        let body = body.map(|b| {
            if b.chars().count() > MAX_STORED_BODY {
                let cut: String = b.chars().take(MAX_STORED_BODY).collect();
                format!("{cut}…")
            } else {
                b
            }
        });
        let early = g.early.remove(request_id);
        g.entries.push_back(NetEntry {
            seq,
            request_id: request_id.to_string(),
            method: method.to_string(),
            url: url.to_string(),
            resource_type: resource_type.to_string(),
            status: None,
            mime: None,
            req_body: body,
            size: None,
            error: None,
            ms: None,
            started: Instant::now(),
        });
        if let Some(e) = early {
            if let Some(last) = g.entries.back_mut() {
                if let Some((status, mime)) = e.status {
                    last.status = Some(status);
                    last.mime = Some(mime);
                }
                if let Some(size) = e.size {
                    last.size = Some(size.max(0.0) as u64);
                    last.ms = Some(last.started.elapsed().as_millis() as u64);
                }
                if let Some(err) = e.error {
                    last.error = Some(err);
                    last.ms = Some(last.started.elapsed().as_millis() as u64);
                }
            }
        }
        while g.entries.len() > CAPACITY {
            g.entries.pop_front();
        }
    }

    /// Apply `f` to the newest entry with this request id. Returns `false`
    /// (and does nothing) if there is none yet.
    fn with_latest<F: FnOnce(&mut NetEntry)>(&self, request_id: &str, f: F) -> bool {
        let mut g = self.lock();
        g.last_event = Instant::now();
        if let Some(e) = g.entries.iter_mut().rev().find(|e| e.request_id == request_id) {
            f(e);
            true
        } else {
            false
        }
    }

    pub fn on_response(&self, request_id: &str, status: i64, mime: &str) {
        let found = self.with_latest(request_id, |e| {
            e.status = Some(status);
            e.mime = Some(mime.to_string());
        });
        if !found {
            self.lock()
                .stash(request_id, |s| s.status = Some((status, mime.to_string())));
        }
    }

    pub fn on_finished(&self, request_id: &str, size: f64) {
        let found = self.with_latest(request_id, |e| {
            e.size = Some(size.max(0.0) as u64);
            e.ms = Some(e.started.elapsed().as_millis() as u64);
        });
        if !found {
            self.lock().stash(request_id, |s| s.size = Some(size));
        }
    }

    pub fn on_failed(&self, request_id: &str, error: &str) {
        let found = self.with_latest(request_id, |e| {
            e.error = Some(error.to_string());
            e.ms = Some(e.started.elapsed().as_millis() as u64);
        });
        if !found {
            self.lock()
                .stash(request_id, |s| s.error = Some(error.to_string()));
        }
    }

    /// URLs of requests that have started but neither answered nor failed.
    /// Streaming/long-lived resource types and requests older than 30 s are
    /// ignored so one stuck request cannot make the page look busy forever.
    pub fn pending_urls(&self) -> Vec<String> {
        const IGNORED: &[&str] = &["websocket", "eventsource", "ping", "other", "preflight", "cspviolationreport"];
        self.lock()
            .entries
            .iter()
            .filter(|e| e.status.is_none() && e.error.is_none())
            .filter(|e| !IGNORED.contains(&e.resource_type.to_lowercase().as_str()))
            .filter(|e| e.started.elapsed() < Duration::from_secs(30))
            .map(|e| e.url.clone())
            .collect()
    }

    /// Time since the last request event.
    pub fn quiet_for(&self) -> Duration {
        self.lock().last_event.elapsed()
    }

    /// Sequence number of the newest entry (0 if none). Pass to a later
    /// query's `after_seq` to see only what happened in between.
    pub fn mark(&self) -> u64 {
        self.lock().next_seq - 1
    }

    pub fn clear(&self) {
        let mut g = self.lock();
        g.entries.clear();
        g.cursor = g.next_seq - 1;
    }

    pub fn request_id_of(&self, seq: u64) -> Option<(String, Option<String>)> {
        self.lock()
            .entries
            .iter()
            .find(|e| e.seq == seq)
            .map(|e| (e.request_id.clone(), e.mime.clone()))
    }

    /// Run a query. With `since_last_call`, only entries newer than the
    /// previous such call are considered and the cursor advances to the
    /// current end of the log (even past entries the filter skipped).
    /// Returns `(entries, total_matching)`; `entries` is capped at `limit`.
    pub fn query(&self, filter: &NetFilter, since_last_call: bool) -> (Vec<NetEntry>, usize) {
        let mut g = self.lock();
        let mut f = filter.clone();
        if since_last_call {
            f.after_seq = Some(f.after_seq.map_or(g.cursor, |a| a.max(g.cursor)));
        }
        let all: Vec<NetEntry> = g.entries.iter().filter(|e| f.matches(e)).cloned().collect();
        if since_last_call {
            g.cursor = g.next_seq - 1;
        }
        let total = all.len();
        let skip = total.saturating_sub(f.limit.max(1));
        (all.into_iter().skip(skip).collect(), total)
    }
}

fn human_size(n: u64) -> String {
    if n >= 1_048_576 {
        format!("{:.1}MB", n as f64 / 1_048_576.0)
    } else if n >= 1024 {
        format!("{:.1}KB", n as f64 / 1024.0)
    } else {
        format!("{n}B")
    }
}

fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        let cut: String = flat.chars().take(max).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

/// Render entries as compact lines, one per request.
pub fn format_entries(entries: &[NetEntry], total: usize, body_chars: usize) -> String {
    let mut out = String::new();
    out.push_str(UNTRUSTED_BANNER);
    out.push('\n');
    if entries.is_empty() {
        out.push_str("(no matching requests)");
        return out;
    }
    if total > entries.len() {
        out.push_str(&format!(
            "showing the latest {} of {} matching requests\n",
            entries.len(),
            total
        ));
    }
    for e in entries {
        let status = match (&e.error, e.status) {
            (Some(err), _) => format!("FAILED({})", one_line(err, 40)),
            (None, Some(s)) => s.to_string(),
            (None, None) => "pending".to_string(),
        };
        let mut line = format!(
            "#{} {} {} {} [{}]",
            e.seq,
            e.method,
            one_line(&e.url, 200),
            status,
            e.resource_type.to_lowercase()
        );
        if let Some(m) = &e.mime {
            if !m.is_empty() {
                line.push_str(&format!(" {m}"));
            }
        }
        if let Some(s) = e.size {
            line.push_str(&format!(" {}", human_size(s)));
        }
        if let Some(ms) = e.ms {
            line.push_str(&format!(" {ms}ms"));
        }
        if body_chars > 0 {
            if let Some(b) = &e.req_body {
                if !b.is_empty() {
                    line.push_str(&format!(" body={}", one_line(b, body_chars)));
                }
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// Decode a base64 body as text; `None` if it is not valid UTF-8 (binary).
pub fn decode_text_body(b64: &str) -> Option<String> {
    let bytes = STANDARD.decode(b64).ok()?;
    String::from_utf8(bytes).ok()
}

impl BrowserManager {
    /// Fetch a response body from the browser. Returns `(body, is_base64)`.
    pub async fn response_body(&self, request_id: &str) -> Result<(String, bool)> {
        let request_id = request_id.to_string();
        self.with_page(|page| async move {
            let r = page
                .execute(GetResponseBodyParams::new(RequestId::new(request_id)))
                .await?
                .result;
            Ok((r.body, r.base64_encoded))
        })
        .await
    }
}

/// Enable the Network domain on `page` and feed `log` from its events.
/// Call right after the page is created, before the first navigation.
pub async fn attach(page: &Page, log: Arc<NetLog>) -> Result<()> {
    page.execute(EnableParams::default()).await?;

    let mut sent = page.event_listener::<EventRequestWillBeSent>().await?;
    let l = log.clone();
    tokio::spawn(async move {
        while let Some(ev) = sent.next().await {
            let rtype = ev
                .r#type
                .as_ref()
                .and_then(|t| serde_json::to_value(t).ok())
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "Other".to_string());
            let body = ev.request.post_data_entries.as_ref().map(|entries| {
                entries
                    .iter()
                    .filter_map(|p| p.bytes.as_ref())
                    .filter_map(|b| serde_json::to_value(b).ok())
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .filter_map(|b64| STANDARD.decode(b64).ok())
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .collect::<Vec<_>>()
                    .join("")
            });
            l.on_request(
                ev.request_id.inner(),
                &ev.request.method,
                &ev.request.url,
                &rtype,
                body.filter(|b| !b.is_empty()),
            );
        }
    });

    let mut resp = page.event_listener::<EventResponseReceived>().await?;
    let l = log.clone();
    tokio::spawn(async move {
        while let Some(ev) = resp.next().await {
            l.on_response(ev.request_id.inner(), ev.response.status, &ev.response.mime_type);
        }
    });

    let mut fin = page.event_listener::<EventLoadingFinished>().await?;
    let l = log.clone();
    tokio::spawn(async move {
        while let Some(ev) = fin.next().await {
            l.on_finished(ev.request_id.inner(), ev.encoded_data_length);
        }
    });

    let mut failed = page.event_listener::<EventLoadingFailed>().await?;
    let l = log;
    tokio::spawn(async move {
        while let Some(ev) = failed.next().await {
            l.on_failed(ev.request_id.inner(), &ev.error_text);
        }
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_with_sample() -> NetLog {
        let l = NetLog::new();
        l.on_request("a", "GET", "https://x.test/", "Document", None);
        l.on_response("a", 200, "text/html");
        l.on_finished("a", 1500.0);
        l.on_request("b", "POST", "https://x.test/api/cart", "Fetch", Some(r#"{"id":1}"#.into()));
        l.on_response("b", 201, "application/json");
        l.on_finished("b", 20.0);
        l.on_request("c", "GET", "https://x.test/api/user", "XHR", None);
        l.on_response("c", 500, "application/json");
        l.on_finished("c", 10.0);
        l.on_request("d", "GET", "https://cdn.test/a.js", "Script", None);
        l.on_failed("d", "net::ERR_BLOCKED_BY_CLIENT");
        l
    }

    #[test]
    fn default_filter_is_xhr_and_fetch() {
        let l = log_with_sample();
        let (e, total) = l.query(&NetFilter::default(), false);
        assert_eq!(total, 2);
        assert_eq!(e.iter().map(|x| x.seq).collect::<Vec<_>>(), vec![2, 3]);
    }

    #[test]
    fn all_types_and_url_filter() {
        let l = log_with_sample();
        let f = NetFilter {
            types: NetFilter::types_from(Some(vec!["ALL".into()])),
            url_contains: Some("x.test".into()),
            ..Default::default()
        };
        assert_eq!(l.query(&f, false).1, 3);
    }

    #[test]
    fn only_errors_includes_http_errors_and_failures() {
        let l = log_with_sample();
        let f = NetFilter {
            types: vec![],
            only_errors: true,
            ..Default::default()
        };
        let (e, _) = l.query(&f, false);
        assert_eq!(e.iter().map(|x| x.seq).collect::<Vec<_>>(), vec![3, 4]);
    }

    #[test]
    fn since_last_call_returns_only_new_entries() {
        let l = log_with_sample();
        let f = NetFilter::default();
        assert_eq!(l.query(&f, true).1, 2);
        assert_eq!(l.query(&f, true).1, 0);
        l.on_request("e", "GET", "https://x.test/api/new", "Fetch", None);
        let (e, _) = l.query(&f, true);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].url, "https://x.test/api/new");
        // a non-incremental query still sees everything
        assert_eq!(l.query(&f, false).1, 3);
    }

    #[test]
    fn mark_and_after_seq_scope_to_an_action() {
        let l = log_with_sample();
        let mark = l.mark();
        l.on_request("e", "POST", "https://x.test/api/save", "Fetch", None);
        let f = NetFilter {
            after_seq: Some(mark),
            ..Default::default()
        };
        let (e, _) = l.query(&f, false);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].method, "POST");
    }

    #[test]
    fn limit_keeps_the_latest() {
        let l = NetLog::new();
        for i in 0..10 {
            l.on_request(&format!("r{i}"), "GET", &format!("https://x/{i}"), "Fetch", None);
        }
        let f = NetFilter {
            limit: 3,
            ..Default::default()
        };
        let (e, total) = l.query(&f, false);
        assert_eq!(total, 10);
        assert_eq!(e.iter().map(|x| x.seq).collect::<Vec<_>>(), vec![8, 9, 10]);
        assert!(format_entries(&e, total, 0).contains("latest 3 of 10"));
    }

    #[test]
    fn ring_buffer_is_bounded() {
        let l = NetLog::new();
        for i in 0..(CAPACITY + 50) {
            l.on_request(&format!("r{i}"), "GET", "https://x/", "Fetch", None);
        }
        let f = NetFilter {
            limit: usize::MAX / 2,
            ..Default::default()
        };
        assert_eq!(l.query(&f, false).1, CAPACITY);
        assert!(l.request_id_of(1).is_none());
        assert!(l.request_id_of((CAPACITY + 50) as u64).is_some());
    }

    #[test]
    fn redirect_reuses_request_id_and_updates_latest_hop() {
        let l = NetLog::new();
        l.on_request("a", "GET", "https://x/old", "Fetch", None);
        l.on_request("a", "GET", "https://x/new", "Fetch", None);
        l.on_response("a", 200, "text/plain");
        let (e, _) = l.query(&NetFilter::default(), false);
        assert_eq!(e[0].status, None);
        assert_eq!(e[1].status, Some(200));
    }

    #[test]
    fn format_shows_status_body_and_errors() {
        let l = log_with_sample();
        let (e, t) = l.query(
            &NetFilter {
                types: vec![],
                ..Default::default()
            },
            false,
        );
        let s = format_entries(&e, t, 100);
        assert!(s.contains("#2 POST https://x.test/api/cart 201 [fetch] application/json 20B"));
        assert!(s.contains(r#"body={"id":1}"#));
        assert!(s.contains("#3 GET https://x.test/api/user 500"));
        assert!(s.contains("FAILED(net::ERR_BLOCKED_BY_CLIENT)"));
        assert!(s.contains("1.5KB"));
        // body hidden when body_chars == 0
        assert!(!format_entries(&e, t, 0).contains("body="));
    }

    #[test]
    fn body_is_truncated_when_stored() {
        let l = NetLog::new();
        l.on_request("a", "POST", "https://x/", "Fetch", Some("y".repeat(10_000)));
        let (e, _) = l.query(&NetFilter::default(), false);
        assert!(e[0].req_body.as_ref().unwrap().chars().count() <= MAX_STORED_BODY + 1);
    }

    #[test]
    fn clear_resets_view_but_keeps_sequence() {
        let l = log_with_sample();
        l.clear();
        assert_eq!(l.query(&NetFilter::default(), false).1, 0);
        l.on_request("z", "GET", "https://x/", "Fetch", None);
        let (e, _) = l.query(&NetFilter::default(), false);
        assert_eq!(e[0].seq, 5);
    }

    #[test]
    fn events_arriving_before_their_request_are_not_lost() {
        // The four CDP event streams are consumed by independent tasks, so
        // `responseReceived` / `loadingFinished` can be handled before
        // `requestWillBeSent`. They must still end up on the entry.
        let l = NetLog::new();
        l.on_response("a", 200, "application/json");
        l.on_finished("a", 42.0);
        l.on_request("a", "GET", "https://x/api", "Fetch", None);
        let (e, _) = l.query(&NetFilter::default(), false);
        assert_eq!(e[0].status, Some(200));
        assert_eq!(e[0].mime.as_deref(), Some("application/json"));
        assert_eq!(e[0].size, Some(42));
        assert!(l.pending_urls().is_empty());

        let l = NetLog::new();
        l.on_failed("b", "net::ERR_FAILED");
        l.on_request("b", "GET", "https://x/b", "XHR", None);
        let (e, _) = l.query(&NetFilter::default(), false);
        assert_eq!(e[0].error.as_deref(), Some("net::ERR_FAILED"));
        assert!(l.pending_urls().is_empty());
    }

    #[test]
    fn early_events_only_apply_to_their_own_request_and_once() {
        let l = NetLog::new();
        l.on_response("a", 200, "text/plain");
        l.on_request("other", "GET", "https://x/other", "Fetch", None);
        let (e, _) = l.query(&NetFilter::default(), false);
        assert_eq!(e[0].status, None); // "a"'s response did not leak onto "other"
        l.on_request("a", "GET", "https://x/a", "Fetch", None);
        l.on_request("a", "GET", "https://x/a-redirect", "Fetch", None); // later hop
        let (e, _) = l.query(&NetFilter::default(), false);
        assert_eq!(e[1].status, Some(200));
        assert_eq!(e[2].status, None); // the stash is consumed once
    }

    #[test]
    fn early_event_stash_is_bounded() {
        let l = NetLog::new();
        for i in 0..(EARLY_CAPACITY + 50) {
            l.on_response(&format!("r{i}"), 200, "text/plain");
        }
        // the oldest were evicted, the newest are still applied
        l.on_request("r0", "GET", "https://x/0", "Fetch", None);
        l.on_request(&format!("r{}", EARLY_CAPACITY + 49), "GET", "https://x/last", "Fetch", None);
        let (e, _) = l.query(&NetFilter { limit: 10, ..Default::default() }, false);
        assert_eq!(e[0].status, None);
        assert_eq!(e[1].status, Some(200));
    }

    #[test]
    fn pending_and_quiet_tracking() {
        let l = NetLog::new();
        assert!(l.pending_urls().is_empty());
        l.on_request("a", "GET", "https://x/api", "Fetch", None);
        l.on_request("w", "GET", "wss://x/socket", "WebSocket", None);
        assert_eq!(l.pending_urls(), vec!["https://x/api"]); // websockets ignored
        assert!(l.quiet_for() < Duration::from_secs(1));
        l.on_response("a", 200, "application/json");
        assert!(l.pending_urls().is_empty());
        l.on_request("b", "GET", "https://x/b", "XHR", None);
        l.on_failed("b", "net::ERR_ABORTED");
        assert!(l.pending_urls().is_empty());
        std::thread::sleep(Duration::from_millis(60));
        assert!(l.quiet_for() >= Duration::from_millis(50));
        l.on_finished("a", 1.0);
        assert!(l.quiet_for() < Duration::from_millis(50)); // events reset the quiet timer
    }

    #[test]
    fn decode_text_body_text_vs_binary() {
        assert_eq!(decode_text_body("aGVsbG8=").as_deref(), Some("hello"));
        assert_eq!(decode_text_body("/9j/4AAQ"), None); // JPEG magic: not UTF-8
        assert_eq!(decode_text_body("!!!"), None);
    }

    #[test]
    fn empty_result_message() {
        assert!(format_entries(&[], 0, 100).contains("no matching requests"));
    }
}
