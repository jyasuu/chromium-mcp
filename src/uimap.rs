//! Self-validating UI maps (feature: `uimap`).
//!
//! A UI map records, for one page, which controls exist and how to locate them
//! (the same recommended Playwright locators as `inspect_locators`), plus
//! human notes such as preconditions. Unlike a hand-written Markdown file it
//! can tell when it has gone stale: every entry stores its controls, so a
//! later visit can report which controls were added or removed.
//!
//! Entries live in a directory as `<name>.json` (data) and `<name>.md`
//! (readable by people and models).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

use crate::sitemap::{controls_fingerprint, locator_of_line};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct UiMapEntry {
    pub name: String,
    pub url: String,
    /// `sitemap::url_template` of `url`: which pages this entry describes.
    pub template: String,
    pub title: String,
    /// Seconds since the Unix epoch.
    pub saved_at: u64,
    pub notes: String,
    pub headings: Vec<String>,
    /// Lines in the `inspect_locators` format.
    pub controls: Vec<String>,
    pub fingerprint: String,
}

impl UiMapEntry {
    pub fn new(
        name: String,
        url: String,
        template: String,
        title: String,
        notes: String,
        headings: Vec<String>,
        controls: Vec<String>,
    ) -> Self {
        let fingerprint = controls_fingerprint(&controls);
        Self {
            name,
            url,
            template,
            title,
            saved_at: now_secs(),
            notes,
            headings,
            controls,
            fingerprint,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Drift {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

impl Drift {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }

    pub fn summary(&self) -> String {
        if self.is_empty() {
            return "no drift: the controls match the saved map".to_string();
        }
        let mut s = format!(
            "DRIFT: {} control(s) added, {} removed since the map was saved",
            self.added.len(),
            self.removed.len()
        );
        for a in self.added.iter().take(10) {
            s.push_str(&format!("\n  + {a}"));
        }
        for r in self.removed.iter().take(10) {
            s.push_str(&format!("\n  - {r}"));
        }
        let more = self.added.len().saturating_sub(10) + self.removed.len().saturating_sub(10);
        if more > 0 {
            s.push_str(&format!("\n  … and {more} more"));
        }
        s
    }
}

/// Compare saved controls with the controls found on the live page, by
/// locator (descriptions such as `[disabled]` are ignored).
pub fn drift(saved: &[String], live: &[String]) -> Drift {
    let set = |v: &[String]| -> BTreeSet<String> {
        v.iter().map(|l| locator_of_line(l).to_string()).collect()
    };
    let (a, b) = (set(saved), set(live));
    Drift {
        added: b.difference(&a).cloned().collect(),
        removed: a.difference(&b).cloned().collect(),
    }
}

/// Only `[A-Za-z0-9_-]`, 1–60 chars: no path separators, no dots.
pub fn sanitize_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 60 {
        return Err("name must be 1-60 characters".to_string());
    }
    if !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("name may only contain letters, digits, `-` and `_`".to_string());
    }
    Ok(n.to_string())
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `YYYY-MM-DD` (UTC) from Unix seconds.
pub fn fmt_date(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn render_md(e: &UiMapEntry) -> String {
    let mut o = String::new();
    o.push_str(&format!("# UI map: {}\n\n", e.name));
    o.push_str(&format!(
        "- page: {}\n- title: {}\n- saved: {}\n- controls fingerprint: `{}`\n",
        e.url,
        e.title,
        fmt_date(e.saved_at),
        e.fingerprint
    ));
    if !e.notes.trim().is_empty() {
        o.push_str(&format!("\n## Notes / preconditions\n{}\n", e.notes.trim()));
    }
    if !e.headings.is_empty() {
        o.push_str("\n## Headings\n");
        for h in &e.headings {
            o.push_str(&format!("- {h}\n"));
        }
    }
    o.push_str("\n## Controls (recommended Playwright locators)\n");
    if e.controls.is_empty() {
        o.push_str("(none)\n");
    }
    for c in &e.controls {
        o.push_str(&format!("- `{}`\n", c.replace("   ", "  ")));
    }
    o
}

pub struct UiMapStore {
    dir: PathBuf,
}

impl UiMapStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &PathBuf {
        &self.dir
    }

    pub fn save(&self, e: &UiMapEntry) -> Result<PathBuf> {
        let name = sanitize_name(&e.name).map_err(|m| anyhow!(m))?;
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("cannot create {}", self.dir.display()))?;
        let json = serde_json::to_string_pretty(e)?;
        fs::write(self.dir.join(format!("{name}.json")), json)?;
        let md = self.dir.join(format!("{name}.md"));
        fs::write(&md, render_md(e))?;
        Ok(md)
    }

    pub fn load(&self, name: &str) -> Result<Option<UiMapEntry>> {
        let name = sanitize_name(name).map_err(|m| anyhow!(m))?;
        let p = self.dir.join(format!("{name}.json"));
        if !p.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&p)?;
        Ok(Some(serde_json::from_str(&raw).with_context(|| format!("corrupt entry {}", p.display()))?))
    }

    /// All readable entries, sorted by name. Corrupt files are skipped.
    pub fn list(&self) -> Vec<UiMapEntry> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(&self.dir) {
            for f in rd.flatten() {
                let p = f.path();
                if p.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(raw) = fs::read_to_string(&p) {
                    if let Ok(e) = serde_json::from_str::<UiMapEntry>(&raw) {
                        out.push(e);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn find_by_template(&self, template: &str) -> Vec<UiMapEntry> {
        self.list().into_iter().filter(|e| e.template == template).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("chromium-mcp-uimap-test-{}-{}-{}", tag, std::process::id(), now_secs()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn entry(name: &str, controls: &[&str]) -> UiMapEntry {
        UiMapEntry::new(
            name.into(),
            "https://x.test/checkout".into(),
            "https://x.test/checkout".into(),
            "Checkout".into(),
            "Log in as a customer first.".into(),
            vec!["h1: Checkout".into()],
            controls.iter().map(|s| s.to_string()).collect(),
        )
    }

    #[test]
    fn dates() {
        assert_eq!(fmt_date(0), "1970-01-01");
        assert_eq!(fmt_date(86_400 * 365), "1971-01-01");
        assert_eq!(fmt_date(1_700_000_000), "2023-11-14");
        assert_eq!(fmt_date(951_782_400), "2000-02-29"); // leap day
        assert_eq!(fmt_date(1_782_432_000), "2026-06-26");
    }

    #[test]
    fn names_are_sanitised() {
        assert!(sanitize_name("checkout-v2_a").is_ok());
        assert!(sanitize_name("../etc/passwd").is_err());
        assert!(sanitize_name("a/b").is_err());
        assert!(sanitize_name("a.b").is_err());
        assert!(sanitize_name("").is_err());
        assert!(sanitize_name("  ").is_err());
        assert!(sanitize_name(&"a".repeat(61)).is_err());
        assert_eq!(sanitize_name(" ok ").unwrap(), "ok");
    }

    #[test]
    fn drift_detects_added_removed_and_ignores_descriptions() {
        let saved = vec!["getByLabel('A')   <input>".to_string(), "getByRole('button', { name: 'Go' })   <button>".to_string()];
        let same = vec!["getByRole('button', { name: 'Go' })   <button> [disabled]".to_string(), "getByLabel('A')   <input> required".to_string()];
        assert!(drift(&saved, &same).is_empty());
        assert!(drift(&saved, &same).summary().starts_with("no drift"));
        let live = vec!["getByLabel('A')   <input>".to_string(), "getByLabel('B')   <input>".to_string()];
        let d = drift(&saved, &live);
        assert_eq!(d.added, vec!["getByLabel('B')"]);
        assert_eq!(d.removed, vec!["getByRole('button', { name: 'Go' })"]);
        let s = d.summary();
        assert!(s.starts_with("DRIFT: 1 control(s) added, 1 removed") && s.contains("+ getByLabel('B')"));
    }

    #[test]
    fn drift_summary_is_capped() {
        let live: Vec<String> = (0..30).map(|i| format!("getByLabel('L{i}')   <input>")).collect();
        let s = drift(&[], &live).summary();
        assert!(s.contains("30 control(s) added") && s.contains("and 20 more"));
    }

    #[test]
    fn store_roundtrip_list_and_template_lookup() {
        let dir = tmp("rt");
        let st = UiMapStore::new(dir.clone());
        assert!(st.list().is_empty());
        assert!(st.load("nope").unwrap().is_none());
        let e = entry("checkout", &["getByLabel('Email')   <input>"]);
        let md = st.save(&e).unwrap();
        assert!(md.ends_with("checkout.md"));
        assert_eq!(st.load("checkout").unwrap().unwrap(), e);
        let text = fs::read_to_string(md).unwrap();
        assert!(text.contains("# UI map: checkout") && text.contains("Log in as a customer first.") && text.contains("`getByLabel('Email')  <input>`"));
        st.save(&entry("another", &[])).unwrap();
        assert_eq!(st.list().iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["another", "checkout"]);
        assert_eq!(st.find_by_template("https://x.test/checkout").len(), 2);
        assert!(st.find_by_template("https://x.test/other").is_empty());
        // overwrite keeps one entry
        st.save(&entry("checkout", &["getByLabel('Z')   <input>"])).unwrap();
        assert_eq!(st.list().len(), 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn save_rejects_traversal_and_corrupt_files_are_skipped() {
        let dir = tmp("bad");
        let st = UiMapStore::new(dir.clone());
        assert!(st.save(&entry("../evil", &[])).is_err());
        assert!(st.load("../evil").is_err());
        st.save(&entry("good", &[])).unwrap();
        fs::write(dir.join("broken.json"), "{ not json").unwrap();
        assert_eq!(st.list().len(), 1);
        assert!(st.load("broken").is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fingerprint_follows_controls() {
        let a = entry("a", &["getByLabel('A')   <input>"]);
        let b = entry("b", &["getByLabel('A')   <input> required"]);
        let c = entry("c", &["getByLabel('C')   <input>"]);
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_ne!(a.fingerprint, c.fingerprint);
    }
}
