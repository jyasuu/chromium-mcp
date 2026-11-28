//! Browser-side half of the opt-in `snapshot` feature: fetching the AX tree and
//! acting on refs. Kept out of `browser.rs` so the core stays untouched.

use std::collections::HashSet;

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures::StreamExt;
use chromiumoxide::cdp::browser_protocol::accessibility::GetFullAxTreeParams;
use chromiumoxide::cdp::browser_protocol::dom::{
    BackendNodeId, DescribeNodeParams, FocusParams, GetContentQuadsParams, ResolveNodeParams,
    ScrollIntoViewIfNeededParams,
};
use chromiumoxide::cdp::browser_protocol::page::EventFrameStartedLoading;
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, InsertTextParams,
};
use chromiumoxide::cdp::js_protocol::runtime::{CallArgument, CallFunctionOnParams};
use chromiumoxide::layout::Point;
use chromiumoxide::Page;

use crate::browser::BrowserManager;
use crate::snapshot::{collect_backend_ids, render, Snapshot, SnapshotOptions};

const STALE_HINT: &str = "Call `snapshot` again to get fresh refs.";

impl BrowserManager {
    /// Take a compact accessibility snapshot of the current page.
    ///
    /// If `selector` is given, only the subtree of the first matching element
    /// is printed.
    pub async fn snapshot(
        &self,
        selector: Option<String>,
        opts: SnapshotOptions,
    ) -> Result<Snapshot> {
        self.with_page(|page| async move {
            let url = page.url().await?.unwrap_or_default();

            let scope: Option<HashSet<i64>> = match &selector {
                None => None,
                Some(sel) => {
                    let el = page
                        .find_element(sel.as_str())
                        .await
                        .with_context(|| format!("no element matching selector `{sel}`"))?;
                    let described = page
                        .execute(
                            DescribeNodeParams::builder()
                                .backend_node_id(el.backend_node_id)
                                .depth(-1)
                                .pierce(true)
                                .build(),
                        )
                        .await?;
                    let tree = serde_json::to_value(&described.result.node)?;
                    let mut set = HashSet::new();
                    collect_backend_ids(&tree, &mut set);
                    Some(set)
                }
            };

            let ax = page.execute(GetFullAxTreeParams::default()).await?;
            let nodes = serde_json::to_value(&ax.result.nodes)?;
            let nodes = nodes
                .as_array()
                .ok_or_else(|| anyhow!("unexpected accessibility tree format"))?;

            let mut refs = self.refs.lock().await;
            Ok(render(
                nodes,
                scope.as_ref(),
                selector.as_deref().unwrap_or(""),
                &opts,
                &mut refs,
                &url,
            ))
        })
        .await
    }

    async fn resolve_ref(&self, r: &str) -> Result<i64> {
        self.refs
            .lock()
            .await
            .resolve(r)
            .ok_or_else(|| anyhow!("unknown ref `{r}` (page changed or no snapshot taken). {STALE_HINT}"))
    }

    /// Real mouse click at the centre of the element behind `r`.
    pub async fn click_ref(&self, r: &str) -> Result<String> {
        let backend = BackendNodeId::new(self.resolve_ref(r).await?);
        let r = r.to_string();
        self.with_page(|page| async move {
            let point = scroll_and_locate(&page, backend)
                .await
                .with_context(|| format!("cannot click ref `{r}`. {STALE_HINT}"))?;
            // Listen for a navigation *before* clicking so we can tell whether
            // the click started one and, if so, wait for it to finish. Without
            // this the returned URL would still be the old page.
            let before = page.url().await?.unwrap_or_default();
            let mut nav = page.event_listener::<EventFrameStartedLoading>().await?;
            page.click(point).await?;
            let navigated = tokio::time::timeout(Duration::from_millis(300), nav.next())
                .await
                .is_ok();
            if navigated {
                let _ = tokio::time::timeout(Duration::from_secs(15), page.wait_for_navigation())
                    .await;
            }
            let url = page.url().await?.unwrap_or_default();
            let note = match (navigated, url == before) {
                (false, _) => "",
                (true, false) => " Page navigated.",
                // A navigation began but the URL did not change: it was
                // cancelled or refused (e.g. by a guardrails origin policy).
                (true, true) => " A navigation started but the page did not change (blocked or cancelled).",
            };
            Ok(format!("Clicked ref {r}.{note} Current url: {url}"))
        })
        .await
    }

    /// Focus the element behind `r` and enter text (optionally replacing its
    /// current content), then optionally press a key.
    pub async fn type_ref(
        &self,
        r: &str,
        text: &str,
        clear: bool,
        press_key_after: Option<&str>,
    ) -> Result<()> {
        let backend = BackendNodeId::new(self.resolve_ref(r).await?);
        let r = r.to_string();
        let text = text.to_string();
        let key = press_key_after.map(str::to_string);
        self.with_page(|page| async move {
            focus_and_prepare(&page, backend, clear)
                .await
                .with_context(|| format!("cannot type into ref `{r}`. {STALE_HINT}"))?;
            if !text.is_empty() {
                page.execute(InsertTextParams::new(text)).await?;
            }
            if let Some(k) = key {
                press_key(&page, &k).await?;
            }
            Ok(())
        })
        .await
    }
}

impl BrowserManager {
    /// Choose an option of a native `<select>` by value or visible text.
    pub async fn select_ref(&self, r: &str, value: &str) -> Result<String> {
        let backend = BackendNodeId::new(self.resolve_ref(r).await?);
        let r = r.to_string();
        let value = value.to_string();
        self.with_page(|page| async move {
            let object_id = page
                .execute(ResolveNodeParams::builder().backend_node_id(backend).build())
                .await
                .with_context(|| format!("cannot select in ref `{r}`. {STALE_HINT}"))?
                .result
                .object
                .object_id
                .ok_or_else(|| anyhow!("could not resolve element to a JS object"))?;
            let func = "function(v){ const el = this; \
                if (el.tagName !== 'SELECT') return {ok:false, error:'element is not a <select>'}; \
                const opts = Array.from(el.options); \
                const o = opts.find(o => o.value === v) || opts.find(o => o.text.trim() === v); \
                if (!o) return {ok:false, error:'no option matches', options: opts.slice(0,30).map(o => o.text.trim())}; \
                el.value = o.value; \
                el.dispatchEvent(new Event('input', {bubbles:true})); \
                el.dispatchEvent(new Event('change', {bubbles:true})); \
                return {ok:true, selected:o.text.trim()}; }";
            let resp = page
                .execute(
                    CallFunctionOnParams::builder()
                        .object_id(object_id)
                        .function_declaration(func)
                        .argument(
                            CallArgument::builder()
                                .value(serde_json::Value::String(value.clone()))
                                .build(),
                        )
                        .return_by_value(true)
                        .build()
                        .map_err(|e| anyhow!("failed to build call: {e}"))?,
                )
                .await?;
            let v = resp
                .result
                .result
                .value
                .ok_or_else(|| anyhow!("select script returned nothing"))?;
            if v.get("ok").and_then(|b| b.as_bool()) == Some(true) {
                Ok(format!(
                    "Selected \"{}\" in ref {r}",
                    v.get("selected").and_then(|s| s.as_str()).unwrap_or("")
                ))
            } else {
                Err(anyhow!(
                    "cannot select \"{value}\" in ref {r}: {}",
                    serde_json::to_string(&v).unwrap_or_default()
                ))
            }
        })
        .await
    }
}

async fn scroll_and_locate(page: &Page, backend: BackendNodeId) -> Result<Point> {
    page.execute(
        ScrollIntoViewIfNeededParams::builder()
            .backend_node_id(backend)
            .build(),
    )
    .await
    .context("element no longer exists")?;

    let quads = page
        .execute(
            GetContentQuadsParams::builder()
                .backend_node_id(backend)
                .build(),
        )
        .await?
        .result
        .quads;

    quads
        .iter()
        .map(|q| q.inner())
        .filter(|q| q.len() == 8)
        .filter(|q| quad_area(q) > 1.0)
        .map(|q| {
            Point::new(
                (q[0] + q[2] + q[4] + q[6]) / 4.0,
                (q[1] + q[3] + q[5] + q[7]) / 4.0,
            )
        })
        .next()
        .ok_or_else(|| anyhow!("element is not visible or has no layout box"))
}

/// Shoelace area of a quad given as `[x1,y1, x2,y2, x3,y3, x4,y4]`.
fn quad_area(q: &[f64]) -> f64 {
    let mut sum = 0.0;
    for i in 0..4 {
        let (x1, y1) = (q[i * 2], q[i * 2 + 1]);
        let j = (i + 1) % 4;
        let (x2, y2) = (q[j * 2], q[j * 2 + 1]);
        sum += x1 * y2 - x2 * y1;
    }
    (sum / 2.0).abs()
}

async fn focus_and_prepare(page: &Page, backend: BackendNodeId, clear: bool) -> Result<()> {
    page.execute(FocusParams::builder().backend_node_id(backend).build())
        .await
        .context("element no longer exists or is not focusable")?;

    let object = page
        .execute(ResolveNodeParams::builder().backend_node_id(backend).build())
        .await?
        .result
        .object;
    let object_id = object
        .object_id
        .ok_or_else(|| anyhow!("could not resolve element to a JS object"))?;

    // `clear`: select everything so insertText replaces it.
    // otherwise: move the caret to the end so insertText appends.
    let func = if clear {
        "function(){ if (typeof this.select === 'function') { this.select(); } \
         else if (this.isContentEditable) { const r = document.createRange(); \
         r.selectNodeContents(this); const s = window.getSelection(); \
         s.removeAllRanges(); s.addRange(r); } }"
    } else {
        "function(){ try { if (typeof this.value === 'string' && this.setSelectionRange) { \
         const n = this.value.length; this.setSelectionRange(n, n); } \
         else if (this.isContentEditable) { const r = document.createRange(); \
         r.selectNodeContents(this); r.collapse(false); const s = window.getSelection(); \
         s.removeAllRanges(); s.addRange(r); } } catch (e) {} }"
    };
    page.execute(
        CallFunctionOnParams::builder()
            .object_id(object_id)
            .function_declaration(func)
            .build()
            .map_err(|e| anyhow!("failed to build call: {e}"))?,
    )
    .await?;
    Ok(())
}

/// Dispatch a key press (down + up) at page level, mirroring what
/// chromiumoxide's `Element::press_key` does but without needing an `Element`.
async fn press_key(page: &Page, key: &str) -> Result<()> {
    let def = chromiumoxide::keys::get_key_definition(key)
        .ok_or_else(|| anyhow!("unknown key `{key}` (examples: Enter, Tab, Escape, ArrowDown)"))?;
    let mut cmd = DispatchKeyEventParams::builder();
    let down_type = if let Some(txt) = def.text {
        cmd = cmd.text(txt);
        DispatchKeyEventType::KeyDown
    } else if def.key.len() == 1 {
        cmd = cmd.text(def.key);
        DispatchKeyEventType::KeyDown
    } else {
        DispatchKeyEventType::RawKeyDown
    };
    cmd = cmd
        .key(def.key)
        .code(def.code)
        .windows_virtual_key_code(def.key_code)
        .native_virtual_key_code(def.key_code);

    page.execute(
        cmd.clone()
            .r#type(down_type)
            .build()
            .map_err(|e| anyhow!("{e}"))?,
    )
    .await?;
    page.execute(
        cmd.r#type(DispatchKeyEventType::KeyUp)
            .build()
            .map_err(|e| anyhow!("{e}"))?,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::quad_area;

    #[test]
    fn quad_area_of_rectangle() {
        // 10 x 4 rectangle
        let q = [0.0, 0.0, 10.0, 0.0, 10.0, 4.0, 0.0, 4.0];
        assert!((quad_area(&q) - 40.0).abs() < 1e-9);
    }

    #[test]
    fn degenerate_quad_has_zero_area() {
        let q = [5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0];
        assert_eq!(quad_area(&q), 0.0);
    }
}
