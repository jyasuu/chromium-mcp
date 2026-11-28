//! Pure logic behind the `explore` feature: URL normalisation, URL templates
//! (so `/product/1` and `/product/2` count as one page type), the crawl
//! frontier with its limits, fingerprints and report rendering. No browser
//! access here, so everything is unit-tested.

use std::collections::{HashMap, HashSet, VecDeque};

use url::Url;

use crate::guardrails::url_pattern_matches;
use crate::snapshot::UNTRUSTED_BANNER;

/// URL path segments that look like actions with side effects. A crawler must
/// never follow these, whatever the caller configured.
const RISKY_SEGMENTS: &[&str] = &[
    "logout",
    "log-out",
    "log_out",
    "signout",
    "sign-out",
    "sign_out",
    "delete",
    "remove",
    "unsubscribe",
    "deactivate",
    "destroy",
];

/// Resolve `raw` against `base`, drop the fragment, keep only http(s).
pub fn normalize_url(raw: &str, base: &Url) -> Option<Url> {
    let mut u = base.join(raw.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    u.set_fragment(None);
    Some(u)
}

fn is_id_segment(seg: &str) -> bool {
    if seg.is_empty() {
        return false;
    }
    if seg.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    // UUID
    let b = seg.as_bytes();
    if seg.len() == 36 && b[8] == b'-' && b[13] == b'-' && b[18] == b'-' && b[23] == b'-' {
        return seg.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    }
    // long hex string (hashes, object ids)
    seg.len() >= 12 && seg.chars().all(|c| c.is_ascii_hexdigit())
}

/// A stable key for "this kind of page": origin + path with id-like segments
/// replaced by `:id` + the *names* of query parameters (values dropped).
pub fn url_template(u: &Url) -> String {
    let path: Vec<&str> = u
        .path_segments()
        .map(|s| s.collect())
        .unwrap_or_default();
    let path: Vec<String> = path
        .iter()
        .map(|s| {
            if is_id_segment(s) {
                ":id".to_string()
            } else {
                (*s).to_string()
            }
        })
        .collect();
    let mut keys: Vec<String> = u.query_pairs().map(|(k, _)| k.into_owned()).collect();
    keys.sort();
    keys.dedup();
    let q = if keys.is_empty() {
        String::new()
    } else {
        format!("?{}", keys.join("&"))
    };
    format!("{}/{}{}", u.origin().ascii_serialization(), path.join("/"), q)
}

pub fn looks_risky_url(u: &Url) -> bool {
    u.path_segments()
        .map(|mut segs| {
            segs.any(|s| {
                let s = s.to_lowercase();
                RISKY_SEGMENTS.iter().any(|r| s == *r || s.starts_with(&format!("{r}-")) || s.starts_with(&format!("{r}_")))
            })
        })
        .unwrap_or(false)
}

/// FNV-1a, 64 bit. Stable across Rust versions (unlike `DefaultHasher`), so
/// fingerprints stored on disk stay comparable.
pub fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// The locator part of an `inspect_locators` line (text before the
/// `   <tag ...>` description).
pub fn locator_of_line(line: &str) -> &str {
    line.split("   <").next().unwrap_or(line).trim()
}

/// Fingerprint of a page's *controls*: independent of page text and order.
pub fn controls_fingerprint(lines: &[String]) -> String {
    let mut locs: Vec<&str> = lines.iter().map(|l| locator_of_line(l)).collect();
    locs.sort_unstable();
    format!("{:016x}", fnv1a(&locs.join("\n")))
}

// ---------------------------------------------------------------------------
// Frontier
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct CrawlOptions {
    pub max_pages: usize,
    pub max_depth: usize,
    /// Pages visited per URL template (1 = only one `/product/:id`).
    pub per_template: usize,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Skipped {
    pub offsite: usize,
    pub excluded: usize,
    pub template_dup: usize,
    pub too_deep: usize,
    pub blocked: usize,
    pub over_limit: usize,
}

impl Skipped {
    pub fn total(&self) -> usize {
        self.offsite + self.excluded + self.template_dup + self.too_deep + self.blocked + self.over_limit
    }
}

pub struct Frontier {
    start_origin: String,
    opts: CrawlOptions,
    queue: VecDeque<(Url, usize)>,
    seen: HashSet<String>,
    per_template: HashMap<String, usize>,
    pub skipped: Skipped,
}

impl Frontier {
    pub fn new(start: Url, opts: CrawlOptions) -> Self {
        let mut f = Self {
            start_origin: start.origin().ascii_serialization(),
            opts,
            queue: VecDeque::new(),
            seen: HashSet::new(),
            per_template: HashMap::new(),
            skipped: Skipped::default(),
        };
        f.seen.insert(start.as_str().to_string());
        *f.per_template.entry(url_template(&start)).or_default() += 1;
        f.queue.push_back((start, 0));
        f
    }

    pub fn next(&mut self) -> Option<(Url, usize)> {
        self.queue.pop_front()
    }

    /// Record that `u` was reached by redirect so it is not visited again.
    pub fn mark_seen(&mut self, u: &Url) {
        self.seen.insert(u.as_str().to_string());
    }

    /// Consider a discovered link. `allowed` is the guardrails check.
    pub fn offer(&mut self, u: Url, depth: usize, allowed: &dyn Fn(&str) -> Result<(), String>) {
        if self.seen.contains(u.as_str()) {
            return;
        }
        if u.origin().ascii_serialization() != self.start_origin {
            self.skipped.offsite += 1;
            self.seen.insert(u.as_str().to_string());
            return;
        }
        if depth > self.opts.max_depth {
            self.skipped.too_deep += 1;
            self.seen.insert(u.as_str().to_string());
            return;
        }
        let s = u.as_str();
        let excluded = looks_risky_url(&u)
            || self.opts.exclude.iter().any(|p| url_pattern_matches(p, s))
            || (!self.opts.include.is_empty()
                && !self.opts.include.iter().any(|p| url_pattern_matches(p, s)));
        if excluded {
            self.skipped.excluded += 1;
            self.seen.insert(s.to_string());
            return;
        }
        if allowed(s).is_err() {
            self.skipped.blocked += 1;
            self.seen.insert(s.to_string());
            return;
        }
        let t = url_template(&u);
        let n = self.per_template.entry(t).or_default();
        if *n >= self.opts.per_template {
            self.skipped.template_dup += 1;
            self.seen.insert(s.to_string());
            return;
        }
        *n += 1;
        self.seen.insert(s.to_string());
        self.queue.push_back((u, depth));
    }

    /// Anything still queued when the page limit is reached.
    pub fn drain_over_limit(&mut self) {
        self.skipped.over_limit += self.queue.len();
        self.queue.clear();
    }
}

// ---------------------------------------------------------------------------
// Data + rendering
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct FormInfo {
    pub action: String,
    pub method: String,
    pub fields: Vec<String>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct PageInfo {
    pub index: usize,
    pub url: String,
    pub title: String,
    pub depth: usize,
    pub headings: Vec<String>,
    pub forms: Vec<FormInfo>,
    /// Lines in the `inspect_locators` format.
    pub controls: Vec<String>,
    /// `METHOD path status` of XHR/fetch calls seen while loading.
    pub api: Vec<String>,
    pub links_out: usize,
    pub fingerprint: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SiteMap {
    pub start: String,
    pub pages: Vec<PageInfo>,
    #[serde(skip)]
    pub skipped: Skipped,
}

pub fn render_page_md(p: &PageInfo) -> String {
    let mut o = String::new();
    o.push_str(&format!("# {}\n\n", if p.title.is_empty() { &p.url } else { &p.title }));
    o.push_str(&format!("- url: {}\n- depth: {}\n- controls fingerprint: `{}`\n", p.url, p.depth, p.fingerprint));
    if let Some(e) = &p.error {
        o.push_str(&format!("- error: {e}\n"));
        return o;
    }
    if !p.headings.is_empty() {
        o.push_str("\n## Headings\n");
        for h in &p.headings {
            o.push_str(&format!("- {h}\n"));
        }
    }
    if !p.forms.is_empty() {
        o.push_str("\n## Forms\n");
        for f in &p.forms {
            let action = if f.action.is_empty() { "(same page)" } else { &f.action };
            o.push_str(&format!("- {} {} — fields: {}\n", f.method.to_uppercase(), action, f.fields.join(", ")));
        }
    }
    if !p.controls.is_empty() {
        o.push_str("\n## Controls (recommended Playwright locators)\n");
        for c in &p.controls {
            o.push_str(&format!("- `{}`\n", c.replace("   ", "  ")));
        }
    }
    if !p.api.is_empty() {
        o.push_str("\n## API calls seen while loading\n");
        for a in &p.api {
            o.push_str(&format!("- {a}\n"));
        }
    }
    o
}

pub fn render_index(map: &SiteMap) -> String {
    let mut o = String::new();
    o.push_str(UNTRUSTED_BANNER);
    o.push('\n');
    o.push_str(&format!("explored from {} — {} page(s)\n", map.start, map.pages.len()));
    for p in &map.pages {
        let tail = match &p.error {
            Some(e) => format!("ERROR {e}"),
            None => format!(
                "forms:{} controls:{} api:{} links:{}",
                p.forms.len(),
                p.controls.len(),
                p.api.len(),
                p.links_out
            ),
        };
        o.push_str(&format!(
            "#{} d{} {} \"{}\" {}\n",
            p.index,
            p.depth,
            p.url,
            p.title.replace('\n', " "),
            tail
        ));
    }
    let s = &map.skipped;
    if s.total() > 0 {
        o.push_str(&format!(
            "skipped: {} offsite, {} excluded/risky, {} same-template, {} too deep, {} blocked by guardrails, {} over page limit\n",
            s.offsite, s.excluded, s.template_dup, s.too_deep, s.blocked, s.over_limit
        ));
    }
    o.push_str("Use `explore_get` with a page number for locators, forms and API calls.");
    o
}

/// Filesystem-safe slug for a URL's path.
pub fn slug(u: &str) -> String {
    let path = Url::parse(u)
        .map(|u| u.path().to_string())
        .unwrap_or_else(|_| u.to_string());
    let s: String = path
        .trim_matches('/')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let s = s.trim_matches('-').to_string();
    let s: String = s.chars().take(40).collect();
    if s.is_empty() { "home".to_string() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }
    fn ok(_: &str) -> Result<(), String> {
        Ok(())
    }
    fn opts() -> CrawlOptions {
        CrawlOptions {
            max_pages: 10,
            max_depth: 2,
            per_template: 1,
            include: vec![],
            exclude: vec![],
        }
    }

    #[test]
    fn normalize_resolves_strips_fragment_and_filters_schemes() {
        let base = u("https://x.test/a/b.html");
        assert_eq!(normalize_url("../c#top", &base).unwrap().as_str(), "https://x.test/c");
        assert_eq!(normalize_url("/d?q=1", &base).unwrap().as_str(), "https://x.test/d?q=1");
        assert!(normalize_url("mailto:a@b.c", &base).is_none());
        assert!(normalize_url("javascript:void(0)", &base).is_none());
        assert!(normalize_url("tel:123", &base).is_none());
    }

    #[test]
    fn templates_collapse_ids_and_ignore_query_values() {
        assert_eq!(url_template(&u("https://x.test/product/1")), url_template(&u("https://x.test/product/22")));
        assert_ne!(url_template(&u("https://x.test/product/1")), url_template(&u("https://x.test/category/1")));
        assert_eq!(
            url_template(&u("https://x.test/s?q=a&page=2")),
            url_template(&u("https://x.test/s?page=9&q=zzz"))
        );
        assert_ne!(url_template(&u("https://x.test/s?q=a")), url_template(&u("https://x.test/s?q=a&page=2")));
        assert_eq!(
            url_template(&u("https://x.test/o/123e4567-e89b-12d3-a456-426614174000/edit")),
            "https://x.test/o/:id/edit"
        );
        assert_eq!(url_template(&u("https://x.test/f/5f3c9a1b2c4d")), "https://x.test/f/:id");
        // words are not ids
        assert_eq!(url_template(&u("https://x.test/about")), "https://x.test/about");
    }

    #[test]
    fn risky_urls() {
        assert!(looks_risky_url(&u("https://x.test/logout")));
        assert!(looks_risky_url(&u("https://x.test/account/delete")));
        assert!(looks_risky_url(&u("https://x.test/users/5/delete-account")));
        assert!(looks_risky_url(&u("https://x.test/sign_out")));
        assert!(!looks_risky_url(&u("https://x.test/blog/deleted-scenes-review")));
        assert!(!looks_risky_url(&u("https://x.test/products")));
    }

    #[test]
    fn fnv_is_stable_and_fingerprint_ignores_order_and_description() {
        assert_eq!(fnv1a(""), 0xcbf29ce484222325);
        assert_eq!(fnv1a("a"), 0xaf63dc4c8601ec8c);
        let a = vec!["getByLabel('A')   <input> required".to_string(), "getByRole('button', { name: 'Go' })   <button>".to_string()];
        let b = vec!["getByRole('button', { name: 'Go' })   <button> [disabled]".to_string(), "getByLabel('A')   <input>".to_string()];
        assert_eq!(controls_fingerprint(&a), controls_fingerprint(&b));
        let c = vec!["getByLabel('A')   <input>".to_string()];
        assert_ne!(controls_fingerprint(&a), controls_fingerprint(&c));
        assert_eq!(locator_of_line("getByTestId('x')   <input type=email>  css: #e"), "getByTestId('x')");
    }

    #[test]
    fn frontier_same_origin_depth_and_dedupe() {
        let mut f = Frontier::new(u("https://x.test/"), opts());
        assert_eq!(f.next().unwrap().1, 0);
        f.offer(u("https://x.test/a"), 1, &ok);
        f.offer(u("https://x.test/a"), 1, &ok); // duplicate
        f.offer(u("https://other.test/"), 1, &ok);
        f.offer(u("https://x.test/deep"), 3, &ok);
        assert_eq!(f.skipped.offsite, 1);
        assert_eq!(f.skipped.too_deep, 1);
        let (url, d) = f.next().unwrap();
        assert_eq!((url.path(), d), ("/a", 1));
        assert!(f.next().is_none());
        // start URL is never queued twice
        f.offer(u("https://x.test/"), 1, &ok);
        assert!(f.next().is_none());
    }

    #[test]
    fn frontier_per_template_limit() {
        let mut f = Frontier::new(u("https://x.test/"), opts());
        f.next();
        for i in 1..=5 {
            f.offer(u(&format!("https://x.test/product/{i}")), 1, &ok);
        }
        assert_eq!(f.skipped.template_dup, 4);
        assert_eq!(f.next().unwrap().0.path(), "/product/1");
        assert!(f.next().is_none());
        let mut o = opts();
        o.per_template = 3;
        let mut f = Frontier::new(u("https://x.test/"), o);
        f.next();
        for i in 1..=5 {
            f.offer(u(&format!("https://x.test/product/{i}")), 1, &ok);
        }
        assert_eq!(f.skipped.template_dup, 2);
    }

    #[test]
    fn frontier_exclude_include_risky_and_guard() {
        let mut o = opts();
        o.exclude = vec!["*/admin/*".into()];
        let mut f = Frontier::new(u("https://x.test/"), o);
        f.next();
        f.offer(u("https://x.test/logout"), 1, &ok);
        f.offer(u("https://x.test/admin/users"), 1, &ok);
        assert_eq!(f.skipped.excluded, 2);
        let deny = |s: &str| if s.contains("secret") { Err("no".to_string()) } else { Ok(()) };
        f.offer(u("https://x.test/secret"), 1, &deny);
        assert_eq!(f.skipped.blocked, 1);
        assert!(f.next().is_none());

        let mut o = opts();
        o.include = vec!["https://x.test/docs/*".into()];
        let mut f = Frontier::new(u("https://x.test/"), o);
        f.next();
        f.offer(u("https://x.test/docs/a"), 1, &ok);
        f.offer(u("https://x.test/blog/a"), 1, &ok);
        assert_eq!(f.skipped.excluded, 1);
        assert_eq!(f.next().unwrap().0.path(), "/docs/a");
    }

    #[test]
    fn over_limit_counts_queue() {
        let mut f = Frontier::new(u("https://x.test/"), opts());
        f.next();
        f.offer(u("https://x.test/a"), 1, &ok);
        f.offer(u("https://x.test/b"), 1, &ok);
        f.drain_over_limit();
        assert_eq!(f.skipped.over_limit, 2);
        assert!(f.next().is_none());
    }

    #[test]
    fn rendering() {
        let p = PageInfo {
            index: 1,
            url: "https://x.test/".into(),
            title: "Home".into(),
            headings: vec!["h1: Welcome".into()],
            forms: vec![FormInfo { action: "/s".into(), method: "get".into(), fields: vec!["q:text".into()] }],
            controls: vec!["getByLabel('Q')   <input>".into()],
            api: vec!["GET /api/x 200".into()],
            fingerprint: "abc".into(),
            ..Default::default()
        };
        let md = render_page_md(&p);
        assert!(md.contains("# Home") && md.contains("GET /s — fields: q:text"));
        assert!(md.contains("`getByLabel('Q')  <input>`") && md.contains("GET /api/x 200"));
        let map = SiteMap { start: p.url.clone(), pages: vec![p], skipped: Skipped { offsite: 2, ..Default::default() } };
        let idx = render_index(&map);
        assert!(idx.contains("untrusted") && idx.contains("#1 d0") && idx.contains("2 offsite"));
        let err = PageInfo { index: 2, url: "https://x.test/e".into(), error: Some("timeout".into()), ..Default::default() };
        assert!(render_page_md(&err).contains("error: timeout"));
    }

    #[test]
    fn slugs_are_filesystem_safe() {
        assert_eq!(slug("https://x.test/"), "home");
        // URL parsing percent-encodes the space (%20); only safe characters remain.
        assert_eq!(slug("https://x.test/a/b c.html"), "a-b-20c-html");
        assert!(slug("https://x.test/a/b?c=<script>.html").chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        assert_eq!(slug("https://x.test/../../etc/passwd"), "etc-passwd");
        assert!(slug(&format!("https://x.test/{}", "a".repeat(200))).len() <= 40);
    }
}
