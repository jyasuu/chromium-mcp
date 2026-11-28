//! Site exploration (feature: `explore`).
//!
//! A deterministic breadth-first crawl (no model involved) that visits pages in
//! a *separate tab* and records, per page: title, headings, forms, controls
//! with recommended Playwright locators, and the API calls made while loading.
//! It only ever follows links (GET navigations): it never clicks buttons or
//! submits forms. The configured guardrails (origin allow-list, deny patterns)
//! are applied to every visit, on top of the built-in "never follow logout /
//! delete / unsubscribe style URLs" rule.
//!
//! The result is kept in memory (`explore_get` reads it page by page, which is
//! the cheap way for a model to consume it) and optionally written to disk.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use url::Url;

use crate::browser::BrowserManager;
use crate::locators::{invocation, INSPECT_SCRIPT};
use crate::network::{NetFilter, NetLog};
use crate::sitemap::{
    controls_fingerprint, normalize_url, render_index, render_page_md, slug, CrawlOptions,
    FormInfo, Frontier, PageInfo, SiteMap,
};

/// Per page: give up after this long.
const PAGE_TIMEOUT: Duration = Duration::from_secs(25);
/// Whole crawl: give up after this long and return what we have.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(150);
/// Time for scripts / XHR to fire after the load event.
const SETTLE: Duration = Duration::from_millis(400);
pub const HARD_MAX_PAGES: usize = 50;
pub const HARD_MAX_DEPTH: usize = 5;

/// In-page script: title, headings, absolute links, forms.
pub const EXPLORE_SCRIPT: &str = r#"
function () {
  const t = s => (s || '').replace(/\s+/g, ' ').trim();
  const headings = Array.from(document.querySelectorAll('h1,h2,h3')).slice(0, 12)
    .map(h => h.tagName.toLowerCase() + ': ' + t(h.innerText).slice(0, 80)).filter(x => x.length > 4);
  const links = Array.from(new Set(Array.from(document.querySelectorAll('a[href]')).map(a => a.href))).slice(0, 400);
  const forms = Array.from(document.forms).slice(0, 10).map(f => ({
    action: f.getAttribute('action') || '',
    method: (f.method || 'get').toLowerCase(),
    fields: Array.from(f.elements)
      .filter(e => (e.name || e.id) && e.type !== 'hidden' && e.type !== 'submit' && e.type !== 'button' && e.tagName !== 'FIELDSET')
      .slice(0, 30).map(e => (e.name || e.id) + ':' + (e.type || e.tagName.toLowerCase()) + (e.required ? '*' : '')),
  }));
  return { title: document.title, headings, links, forms };
}
"#;

#[derive(Clone, Debug)]
pub struct ExploreOptions {
    pub start_url: Option<String>,
    pub crawl: CrawlOptions,
}

/// Holds the latest exploration for `explore_get`.
#[derive(Default)]
pub struct ExploreStore {
    map: Mutex<Option<SiteMap>>,
    /// If set, every exploration is also written below this directory.
    pub out_dir: Option<std::path::PathBuf>,
}

impl ExploreStore {
    pub fn new(out_dir: Option<std::path::PathBuf>) -> Self {
        Self {
            map: Mutex::new(None),
            out_dir,
        }
    }

    pub fn set(&self, m: SiteMap) {
        *self.map.lock().unwrap_or_else(|e| e.into_inner()) = Some(m);
    }

    pub fn index(&self) -> Option<String> {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(render_index)
    }

    pub fn page_md(&self, n: usize) -> Option<Result<String, String>> {
        let g = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.as_ref()?;
        Some(
            m.pages
                .iter()
                .find(|p| p.index == n)
                .map(|p| format!("{}\n{}", crate::snapshot::UNTRUSTED_BANNER, render_page_md(p)))
                .ok_or_else(|| format!("no page #{n}; the last exploration has pages 1..={}", m.pages.len())),
        )
    }
}

/// Write `index.md`, `sitemap.json` and one `NN-slug.md` per page.
pub fn write_to_disk(map: &SiteMap, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir.join("pages"))?;
    std::fs::write(dir.join("index.md"), render_index(map))?;
    std::fs::write(dir.join("sitemap.json"), serde_json::to_string_pretty(map)?)?;
    for p in &map.pages {
        let f = format!("pages/{:02}-{}.md", p.index, slug(&p.url));
        std::fs::write(dir.join(f), render_page_md(p))?;
    }
    Ok(())
}

impl BrowserManager {
    /// Crawl from `opts.start_url` (default: the shared page's URL).
    pub async fn explore(&self, opts: ExploreOptions) -> Result<SiteMap> {
        let start_raw = match opts.start_url.clone() {
            Some(u) => u,
            None => self.current_url().await?,
        };
        let start = Url::parse(&start_raw)
            .ok()
            .and_then(|u| normalize_url(u.as_str(), &u))
            .ok_or_else(|| {
                anyhow!("no usable start URL (`{start_raw}`): pass `start_url` or `navigate` first")
            })?;
        let guard = self.guard.clone();
        let allowed = move |u: &str| -> Result<(), String> {
            match &guard {
                Some(g) => g.check_url(u),
                None => Ok(()),
            }
        };
        allowed(start.as_str()).map_err(|e| anyhow!(e))?;

        self.with_new_tab(|page| async move {
            // A private request log for this tab: it must not pollute the
            // shared `network_log`.
            let net = Arc::new(NetLog::new());
            crate::network::attach(&page, net.clone()).await?;

            let mut frontier = Frontier::new(start.clone(), opts.crawl.clone());
            let mut map = SiteMap {
                start: start.as_str().to_string(),
                ..Default::default()
            };
            let deadline = tokio::time::Instant::now() + TOTAL_TIMEOUT;

            while let Some((url, depth)) = frontier.next() {
                if map.pages.len() >= opts.crawl.max_pages || tokio::time::Instant::now() >= deadline {
                    frontier.drain_over_limit();
                    frontier.skipped.over_limit += 1; // the one just popped
                    break;
                }
                let index = map.pages.len() + 1;
                let mark = net.mark();
                let visit = tokio::time::timeout(PAGE_TIMEOUT, visit_page(&page, &url)).await;
                let mut info = PageInfo {
                    index,
                    url: url.as_str().to_string(),
                    depth,
                    ..Default::default()
                };
                match visit {
                    Err(_) => info.error = Some("timed out".into()),
                    Ok(Err(e)) => info.error = Some(format!("{e:#}")),
                    Ok(Ok(v)) => {
                        let final_url = Url::parse(&v.final_url).unwrap_or_else(|_| url.clone());
                        frontier.mark_seen(&final_url);
                        if final_url.origin() != start.origin() {
                            info.error = Some(format!("redirected off-origin to {final_url}"));
                        } else if let Err(e) = allowed(final_url.as_str()) {
                            info.error = Some(format!("redirected to a blocked URL: {e}"));
                        } else {
                            info.url = final_url.as_str().to_string();
                            info.title = v.title;
                            info.headings = v.headings;
                            info.forms = v.forms;
                            info.controls = v.controls;
                            info.fingerprint = controls_fingerprint(&info.controls);
                            let (calls, _) = net.query(
                                &NetFilter {
                                    after_seq: Some(mark),
                                    limit: 40,
                                    ..Default::default()
                                },
                                false,
                            );
                            let mut api: Vec<String> = calls
                                .iter()
                                .map(|c| {
                                    let path = Url::parse(&c.url)
                                        .map(|u| {
                                            let q = u.query().map(|q| format!("?{q}")).unwrap_or_default();
                                            format!("{}{}", u.path(), q)
                                        })
                                        .unwrap_or_else(|_| c.url.clone());
                                    format!(
                                        "{} {} {}",
                                        c.method,
                                        path,
                                        c.status.map(|s| s.to_string()).unwrap_or_else(|| "?".into())
                                    )
                                })
                                .collect();
                            api.dedup();
                            info.api = api;
                            info.links_out = v.links.len();
                            for l in &v.links {
                                if let Some(n) = normalize_url(l, &final_url) {
                                    frontier.offer(n, depth + 1, &allowed);
                                }
                            }
                        }
                    }
                }
                map.pages.push(info);
            }
            map.skipped = frontier.skipped.clone();
            Ok(map)
        })
        .await
    }
}

struct Visited {
    final_url: String,
    title: String,
    headings: Vec<String>,
    forms: Vec<FormInfo>,
    links: Vec<String>,
    controls: Vec<String>,
}

async fn visit_page(page: &chromiumoxide::Page, url: &Url) -> Result<Visited> {
    page.goto(url.as_str())
        .await
        .with_context(|| format!("navigation to {url} failed"))?;
    tokio::time::sleep(SETTLE).await;
    let final_url = page.url().await?.unwrap_or_else(|| url.to_string());

    let info: Value = page
        .evaluate(format!("({})()", EXPLORE_SCRIPT.trim()))
        .await?
        .into_value()
        .unwrap_or(Value::Null);
    let controls_v: Value = page
        .evaluate(invocation(
            INSPECT_SCRIPT,
            &json!({ "includeHidden": false, "maxItems": 60 }),
        ))
        .await?
        .into_value()
        .unwrap_or(Value::Null);

    let strs = |v: &Value, k: &str| -> Vec<String> {
        v.get(k)
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    let forms = info
        .get("forms")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .map(|f| FormInfo {
                    action: f.get("action").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                    method: f.get("method").and_then(|s| s.as_str()).unwrap_or("get").to_string(),
                    fields: strs(f, "fields"),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Visited {
        final_url,
        title: info.get("title").and_then(|s| s.as_str()).unwrap_or("").to_string(),
        headings: strs(&info, "headings"),
        forms,
        links: strs(&info, "links"),
        controls: strs(&controls_v, "lines"),
    })
}

