//! Multiple tabs (feature: `tabs`).
//!
//! Tool semantics stay unchanged: every tool acts on the *current* tab, and
//! `tab_*` tools change which tab that is. No existing tool gets a new
//! parameter. Tabs opened by the page itself (`window.open`, `target=_blank`)
//! show up in `tab_list` and can be switched to like any other.

use anyhow::{anyhow, Result};
use chromiumoxide::Page;

use crate::browser::BrowserManager;

#[derive(Clone, Debug)]
pub struct TabInfo {
    /// Short id: the first 8 characters of the CDP target id.
    pub id: String,
    pub url: String,
    pub title: String,
    pub current: bool,
}

fn short_id(page: &Page) -> String {
    page.target_id().inner().chars().take(8).collect()
}

/// Resolve an id (full or prefix, at least 4 chars) among `ids`.
pub fn resolve_id<'a>(ids: &'a [String], wanted: &str) -> Result<&'a String, String> {
    let w = wanted.trim().to_lowercase();
    if w.chars().count() < 4 {
        return Err("tab id must be at least 4 characters (see `tab_list`)".to_string());
    }
    let hits: Vec<&String> = ids.iter().filter(|i| i.to_lowercase().starts_with(&w)).collect();
    match hits.len() {
        0 => Err(format!("no tab with id `{wanted}` (see `tab_list`)")),
        1 => Ok(hits[0]),
        _ => Err(format!("tab id `{wanted}` is ambiguous; use more characters")),
    }
}

pub fn format_tabs(tabs: &[TabInfo]) -> String {
    let mut o = format!("{}\n", crate::snapshot::UNTRUSTED_BANNER);
    for t in tabs {
        o.push_str(&format!(
            "{} {}  {}  \"{}\"\n",
            if t.current { "*" } else { " " },
            t.id,
            t.url,
            t.title.replace('\n', " ")
        ));
    }
    o.push_str("(* = current tab; all other tools act on it)");
    o
}

impl BrowserManager {
    async fn ensure_session(&self) -> Result<()> {
        self.with_page(|_| async { Ok(()) }).await
    }

    pub async fn tab_list(&self) -> Result<Vec<TabInfo>> {
        self.ensure_session().await?;
        let (pages, current) = {
            let g = self.session.lock().await;
            let s = g.as_ref().ok_or_else(|| anyhow!("browser session is not available"))?;
            (s.browser.pages().await?, s.page.target_id().inner().clone())
        };
        let mut out = Vec::new();
        for p in pages {
            out.push(TabInfo {
                id: short_id(&p),
                url: p.url().await.ok().flatten().unwrap_or_default(),
                title: p.get_title().await.ok().flatten().unwrap_or_default(),
                current: *p.target_id().inner() == current,
            });
        }
        Ok(out)
    }

    /// Open a new tab and make it current. Navigates to `url` if given (the
    /// caller is responsible for policy checks).
    pub async fn tab_new(&self, url: Option<&str>) -> Result<TabInfo> {
        self.ensure_session().await?;
        let page = {
            let g = self.session.lock().await;
            let s = g.as_ref().ok_or_else(|| anyhow!("browser session is not available"))?;
            s.browser.new_page("about:blank").await?
        };
        self.attach_hooks(&page).await?;
        {
            let mut g = self.session.lock().await;
            if let Some(s) = g.as_mut() {
                s.attached.insert(page.target_id().inner().clone());
                s.page = page.clone();
            }
        }
        self.refs.lock().await.reset();
        if let Some(u) = url {
            page.goto(u).await?;
        }
        Ok(TabInfo {
            id: short_id(&page),
            url: page.url().await.ok().flatten().unwrap_or_default(),
            title: page.get_title().await.ok().flatten().unwrap_or_default(),
            current: true,
        })
    }

    pub async fn tab_switch(&self, wanted: &str) -> Result<TabInfo> {
        self.ensure_session().await?;
        let pages = {
            let g = self.session.lock().await;
            let s = g.as_ref().ok_or_else(|| anyhow!("browser session is not available"))?;
            s.browser.pages().await?
        };
        let ids: Vec<String> = pages.iter().map(short_id).collect();
        let id = resolve_id(&ids, wanted).map_err(|e| anyhow!(e))?.clone();
        let page = pages
            .into_iter()
            .find(|p| short_id(p) == id)
            .ok_or_else(|| anyhow!("tab disappeared"))?;
        // Popups opened by the page have no hooks yet.
        let needs_hooks = {
            let g = self.session.lock().await;
            g.as_ref()
                .map(|s| !s.attached.contains(page.target_id().inner()))
                .unwrap_or(false)
        };
        if needs_hooks {
            self.attach_hooks(&page).await?;
        }
        {
            let mut g = self.session.lock().await;
            if let Some(s) = g.as_mut() {
                s.attached.insert(page.target_id().inner().clone());
                s.page = page.clone();
            }
        }
        let _ = page.bring_to_front().await;
        // Refs belong to the previous tab's DOM.
        self.refs.lock().await.reset();
        Ok(TabInfo {
            id,
            url: page.url().await.ok().flatten().unwrap_or_default(),
            title: page.get_title().await.ok().flatten().unwrap_or_default(),
            current: true,
        })
    }

    /// Close `wanted` (default: the current tab). If the current tab is
    /// closed, another tab becomes current; if it was the last one, a fresh
    /// blank tab is opened so the browser stays usable.
    pub async fn tab_close(&self, wanted: Option<&str>) -> Result<String> {
        self.ensure_session().await?;
        let (pages, current) = {
            let g = self.session.lock().await;
            let s = g.as_ref().ok_or_else(|| anyhow!("browser session is not available"))?;
            (s.browser.pages().await?, s.page.target_id().inner().clone())
        };
        let ids: Vec<String> = pages.iter().map(short_id).collect();
        let target_id = match wanted {
            Some(w) => resolve_id(&ids, w).map_err(|e| anyhow!(e))?.clone(),
            None => current.chars().take(8).collect(),
        };
        let closing_current = current.starts_with(&target_id);
        let page = pages
            .iter()
            .find(|p| short_id(p) == target_id)
            .cloned()
            .ok_or_else(|| anyhow!("tab not found"))?;
        let remaining: Vec<Page> = pages.into_iter().filter(|p| short_id(p) != target_id).collect();
        page.close().await?;
        if !closing_current {
            return Ok(format!("Closed tab {target_id}. Current tab unchanged."));
        }
        self.refs.lock().await.reset();
        match remaining.last() {
            Some(next) => {
                let nid = short_id(next);
                self.tab_switch(&nid).await?;
                Ok(format!("Closed tab {target_id}. Switched to tab {nid}."))
            }
            None => {
                let t = self.tab_new(None).await?;
                Ok(format!("Closed the last tab {target_id}. Opened a new blank tab {}.", t.id))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> Vec<String> {
        vec!["1a2b3c4d".into(), "1a2bffff".into(), "9e8d7c6b".into()]
    }

    #[test]
    fn resolves_unique_prefixes() {
        let i = ids();
        assert_eq!(resolve_id(&i, "9e8d").unwrap(), "9e8d7c6b");
        assert_eq!(resolve_id(&i, "1A2B3C").unwrap(), "1a2b3c4d"); // case-insensitive
        assert_eq!(resolve_id(&i, " 1a2bff ").unwrap(), "1a2bffff");
    }

    #[test]
    fn rejects_short_unknown_and_ambiguous() {
        let i = ids();
        assert!(resolve_id(&i, "1a2").unwrap_err().contains("at least 4"));
        assert!(resolve_id(&i, "dead").unwrap_err().contains("no tab"));
        assert!(resolve_id(&i, "1a2b").unwrap_err().contains("ambiguous"));
    }

    #[test]
    fn formats_listing() {
        let t = vec![
            TabInfo { id: "aaaa1111".into(), url: "https://x/".into(), title: "X".into(), current: true },
            TabInfo { id: "bbbb2222".into(), url: "about:blank".into(), title: "".into(), current: false },
        ];
        let s = format_tabs(&t);
        assert!(s.contains("* aaaa1111  https://x/  \"X\""));
        assert!(s.contains("  bbbb2222  about:blank"));
        assert!(s.contains("untrusted"));
    }
}
