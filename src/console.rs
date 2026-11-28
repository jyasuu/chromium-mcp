//! Console and page-error log (feature: `observe`).
//!
//! Collects `console.*` calls, uncaught exceptions and browser-generated log
//! entries (failed resource loads, CSP violations, deprecations) in a bounded
//! ring buffer, so an agent can ask "did that action break something?" without
//! parsing the page. Consecutive identical messages are collapsed (`x3`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use chromiumoxide::cdp::browser_protocol::log::{EnableParams as LogEnable, EventEntryAdded};
use chromiumoxide::cdp::js_protocol::runtime::{EventConsoleApiCalled, EventExceptionThrown};
use chromiumoxide::Page;
use futures::StreamExt;

use crate::snapshot::UNTRUSTED_BANNER;

const CAPACITY: usize = 300;
const MAX_TEXT: usize = 600;

/// Severity order used for thresholds.
fn rank(level: &str) -> u8 {
    match level {
        "debug" => 0,
        "log" => 1,
        "info" => 2,
        "warn" => 3,
        "error" => 4,
        _ => 1,
    }
}

/// Threshold name -> minimum rank. `all` includes everything.
pub fn threshold(name: Option<&str>) -> Result<u8, String> {
    match name.map(|s| s.trim().to_lowercase()).as_deref() {
        None | Some("warn") | Some("warning") => Ok(3),
        Some("error") => Ok(4),
        Some("info") => Ok(2),
        Some("log") => Ok(1),
        Some("all") | Some("debug") => Ok(0),
        Some(other) => Err(format!(
            "unknown level `{other}` (use error, warn, info, log or all)"
        )),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConsoleEntry {
    pub seq: u64,
    /// debug | log | info | warn | error
    pub level: String,
    /// console | exception | browser
    pub source: &'static str,
    pub text: String,
    pub location: Option<String>,
    pub repeat: u32,
}

#[derive(Clone, Debug)]
pub struct ConsoleFilter {
    pub min_rank: u8,
    pub contains: Option<String>,
    pub after_seq: Option<u64>,
    pub limit: usize,
}

struct Inner {
    entries: VecDeque<ConsoleEntry>,
    next_seq: u64,
    cursor: u64,
}

pub struct ConsoleLog {
    inner: Mutex<Inner>,
}

impl Default for ConsoleLog {
    fn default() -> Self {
        Self::new()
    }
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let c: String = s.chars().take(max).collect();
        format!("{c}…")
    } else {
        s.to_string()
    }
}

impl ConsoleLog {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                entries: VecDeque::new(),
                next_seq: 1,
                cursor: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn push(&self, level: &str, source: &'static str, text: &str, location: Option<String>) {
        let text = cut(text.trim(), MAX_TEXT);
        let mut g = self.lock();
        if let Some(last) = g.entries.back_mut() {
            if last.level == level && last.source == source && last.text == text {
                last.repeat += 1;
                return;
            }
        }
        let seq = g.next_seq;
        g.next_seq += 1;
        g.entries.push_back(ConsoleEntry {
            seq,
            level: level.to_string(),
            source,
            text,
            location,
            repeat: 1,
        });
        while g.entries.len() > CAPACITY {
            g.entries.pop_front();
        }
    }

    #[cfg(test)]
    pub fn mark(&self) -> u64 {
        self.lock().next_seq - 1
    }

    pub fn clear(&self) {
        let mut g = self.lock();
        g.entries.clear();
        g.cursor = g.next_seq - 1;
    }

    /// `(entries, total_matching)`; with `since_last_call` only entries newer
    /// than the previous such query are considered and the cursor advances.
    pub fn query(&self, f: &ConsoleFilter, since_last_call: bool) -> (Vec<ConsoleEntry>, usize) {
        let mut g = self.lock();
        let after = if since_last_call {
            Some(f.after_seq.map_or(g.cursor, |a| a.max(g.cursor)))
        } else {
            f.after_seq
        };
        let all: Vec<ConsoleEntry> = g
            .entries
            .iter()
            .filter(|e| after.map_or(true, |a| e.seq > a))
            .filter(|e| rank(&e.level) >= f.min_rank)
            .filter(|e| f.contains.as_ref().map_or(true, |c| e.text.contains(c.as_str())))
            .cloned()
            .collect();
        if since_last_call {
            g.cursor = g.next_seq - 1;
        }
        let total = all.len();
        let skip = total.saturating_sub(f.limit.max(1));
        (all.into_iter().skip(skip).collect(), total)
    }
}

pub fn format_entries(entries: &[ConsoleEntry], total: usize) -> String {
    let mut o = format!("{UNTRUSTED_BANNER}\n");
    if entries.is_empty() {
        o.push_str("(no matching console messages)");
        return o;
    }
    if total > entries.len() {
        o.push_str(&format!("showing the latest {} of {} messages\n", entries.len(), total));
    }
    for e in entries {
        let rep = if e.repeat > 1 { format!(" (x{})", e.repeat) } else { String::new() };
        let loc = e.location.as_ref().map(|l| format!(" ({l})")).unwrap_or_default();
        o.push_str(&format!(
            "#{} {} [{}] {}{}{}\n",
            e.seq,
            e.level,
            e.source,
            e.text.replace('\n', " ⏎ "),
            loc,
            rep
        ));
    }
    o.trim_end().to_string()
}

fn level_from_console(t: &str) -> &'static str {
    match t {
        "error" | "assert" => "error",
        "warning" => "warn",
        "info" => "info",
        "debug" => "debug",
        _ => "log",
    }
}

fn level_from_log(t: &str) -> &'static str {
    match t {
        "error" => "error",
        "warning" => "warn",
        "info" => "info",
        _ => "debug",
    }
}

fn json_str(v: serde_json::Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

/// Enable the Runtime/Log events on `page` and feed `log`.
pub async fn attach(page: &Page, log: Arc<ConsoleLog>) -> Result<()> {
    let mut calls = page.event_listener::<EventConsoleApiCalled>().await?;
    let l = log.clone();
    tokio::spawn(async move {
        while let Some(ev) = calls.next().await {
            let ty = json_str(serde_json::to_value(&ev.r#type).unwrap_or_default());
            let text = ev
                .args
                .iter()
                .map(|a| match &a.value {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(v) => v.to_string(),
                    None => a
                        .description
                        .clone()
                        .unwrap_or_else(|| json_str(serde_json::to_value(&a.r#type).unwrap_or_default())),
                })
                .collect::<Vec<_>>()
                .join(" ");
            let loc = ev
                .stack_trace
                .as_ref()
                .and_then(|s| s.call_frames.first())
                .map(|f| format!("{}:{}:{}", f.url, f.line_number + 1, f.column_number + 1));
            l.push(level_from_console(&ty), "console", &text, loc);
        }
    });

    let mut errs = page.event_listener::<EventExceptionThrown>().await?;
    let l = log.clone();
    tokio::spawn(async move {
        while let Some(ev) = errs.next().await {
            let d = &ev.exception_details;
            let detail = d
                .exception
                .as_ref()
                .and_then(|e| e.description.clone())
                .map(|s| s.lines().next().unwrap_or("").to_string())
                .unwrap_or_else(|| d.text.clone());
            let loc = d
                .url
                .as_ref()
                .map(|u| format!("{}:{}:{}", u, d.line_number + 1, d.column_number + 1));
            l.push("error", "exception", &detail, loc);
        }
    });

    let mut entries = page.event_listener::<EventEntryAdded>().await?;
    let l = log;
    tokio::spawn(async move {
        while let Some(ev) = entries.next().await {
            let e = &ev.entry;
            let lvl = json_str(serde_json::to_value(&e.level).unwrap_or_default());
            let loc = e.url.clone();
            l.push(level_from_log(&lvl), "browser", &e.text, loc);
        }
    });

    page.execute(LogEnable::default()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(min: u8) -> ConsoleFilter {
        ConsoleFilter { min_rank: min, contains: None, after_seq: None, limit: 30 }
    }

    fn sample() -> ConsoleLog {
        let l = ConsoleLog::new();
        l.push("log", "console", "hello", None);
        l.push("warn", "console", "careful", None);
        l.push("error", "exception", "TypeError: x", Some("http://a/app.js:3:5".into()));
        l.push("debug", "browser", "deprecated", None);
        l.push("error", "browser", "Failed to load resource: 404", Some("http://a/missing".into()));
        l
    }

    #[test]
    fn thresholds() {
        assert_eq!(threshold(None), Ok(3));
        assert_eq!(threshold(Some("WARN")), Ok(3));
        assert_eq!(threshold(Some("error")), Ok(4));
        assert_eq!(threshold(Some("all")), Ok(0));
        assert!(threshold(Some("loud")).unwrap_err().contains("unknown level"));
    }

    #[test]
    fn default_shows_warnings_and_errors_only() {
        let (e, total) = sample().query(&f(3), false);
        assert_eq!(total, 3);
        assert_eq!(e.iter().map(|x| x.seq).collect::<Vec<_>>(), vec![2, 3, 5]);
        assert_eq!(sample().query(&f(4), false).1, 2);
        assert_eq!(sample().query(&f(0), false).1, 5);
        assert_eq!(sample().query(&f(1), false).1, 4); // log, warn, error, error (debug excluded)
    }

    #[test]
    fn contains_and_since_last_call() {
        let l = sample();
        let mut flt = f(0);
        flt.contains = Some("404".into());
        assert_eq!(l.query(&flt, false).1, 1);
        assert_eq!(l.query(&f(3), true).1, 3);
        assert_eq!(l.query(&f(3), true).1, 0);
        l.push("error", "console", "new", None);
        let (e, _) = l.query(&f(3), true);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].text, "new");
    }

    #[test]
    fn mark_scopes_to_an_action() {
        let l = sample();
        let m = l.mark();
        l.push("error", "console", "after", None);
        let mut flt = f(0);
        flt.after_seq = Some(m);
        let (e, _) = l.query(&flt, false);
        assert_eq!(e.len(), 1);
    }

    #[test]
    fn identical_consecutive_messages_collapse() {
        let l = ConsoleLog::new();
        for _ in 0..3 {
            l.push("warn", "console", "same", None);
        }
        l.push("warn", "console", "other", None);
        l.push("warn", "console", "same", None);
        let (e, _) = l.query(&f(0), false);
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].repeat, 3);
        assert!(format_entries(&e, 3).contains("(x3)"));
    }

    #[test]
    fn ring_buffer_and_text_are_bounded() {
        let l = ConsoleLog::new();
        for i in 0..(CAPACITY + 20) {
            l.push("log", "console", &format!("m{i}"), None);
        }
        let mut flt = f(0);
        flt.limit = usize::MAX / 2;
        assert_eq!(l.query(&flt, false).1, CAPACITY);
        l.push("error", "console", &"x".repeat(5000), None);
        let (e, _) = l.query(&f(4), false);
        assert!(e[0].text.chars().count() <= MAX_TEXT + 1);
    }

    #[test]
    fn clear_and_formatting() {
        let l = sample();
        let (e, t) = l.query(&f(3), false);
        let s = format_entries(&e, t);
        assert!(s.contains("untrusted") && s.contains("#3 error [exception] TypeError: x (http://a/app.js:3:5)"));
        l.clear();
        assert!(format_entries(&l.query(&f(0), false).0, 0).contains("no matching console messages"));
        l.push("error", "console", "again", None);
        assert_eq!(l.query(&f(0), false).0[0].seq, 6); // sequence numbers are never reused
    }

    #[test]
    fn newlines_are_flattened_in_output() {
        let l = ConsoleLog::new();
        l.push("error", "console", "line1\nline2", None);
        let (e, t) = l.query(&f(0), false);
        assert!(!format_entries(&e, t).contains("line1\nline2"));
    }
}
