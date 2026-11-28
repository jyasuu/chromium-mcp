//! Action recording and Playwright export (feature: `record`).
//!
//! While recording, every successful `navigate` / click / type / select action
//! is stored together with the *recommended Playwright locator* of the element
//! it touched (computed with the same logic as `inspect_locators`, before the
//! action runs). `export_playwright_test` turns the steps into a ready-to-run
//! `@playwright/test` spec, so an exploration done once by an agent becomes a
//! script that needs no browser tool and no model.
//!
//! [`Recorder`] and the exporter are pure and unit-tested; the locator lookup
//! needs a page and lives in `impl BrowserManager` below.

use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use chromiumoxide::cdp::browser_protocol::dom::{BackendNodeId, ResolveNodeParams};
use chromiumoxide::cdp::js_protocol::runtime::{CallArgument, CallFunctionOnParams};
use serde_json::json;

use crate::browser::BrowserManager;
use crate::locators::{invocation, INSPECT_SCRIPT};

/// Steps kept per recording (a runaway agent must not grow memory unboundedly).
const MAX_STEPS: usize = 500;

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Goto(String),
    Click { locator: String },
    /// Replace the content of a field (`locator.fill`).
    Fill { locator: String, text: String },
    /// Append keystrokes (`locator.pressSequentially`).
    Type { locator: String, text: String },
    Press { locator: String, key: String },
    Select { locator: String, value: String },
    ExpectText(String),
    ExpectUrl(String),
    Comment(String),
}

#[derive(Default)]
struct Inner {
    active: bool,
    title: String,
    steps: Vec<Step>,
    truncated: bool,
}

#[derive(Default)]
pub struct Recorder {
    inner: Mutex<Inner>,
}

impl Recorder {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Begin a fresh recording, discarding any previous one.
    pub fn start(&self, title: Option<String>) {
        let mut g = self.lock();
        *g = Inner {
            active: true,
            title: title.unwrap_or_default(),
            steps: Vec::new(),
            truncated: false,
        };
    }

    /// Stop recording (steps are kept for export). Returns the step count.
    pub fn stop(&self) -> usize {
        let mut g = self.lock();
        g.active = false;
        g.steps.len()
    }

    pub fn is_active(&self) -> bool {
        self.lock().active
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lock().steps.len()
    }

    /// Store a step if a recording is active. Typing twice into the same field
    /// keeps only the last `fill` (what a person would end up with).
    pub fn push(&self, step: Step) {
        let mut g = self.lock();
        if !g.active {
            return;
        }
        if let (Some(Step::Fill { locator: prev, .. }), Step::Fill { locator, .. }) =
            (g.steps.last(), &step)
        {
            if prev == locator {
                g.steps.pop();
            }
        }
        if g.steps.len() >= MAX_STEPS {
            g.truncated = true;
            return;
        }
        g.steps.push(step);
    }

    pub fn export(&self, name: Option<&str>) -> String {
        let g = self.lock();
        let title = name
            .filter(|n| !n.trim().is_empty())
            .map(str::to_string)
            .or_else(|| (!g.title.is_empty()).then(|| g.title.clone()))
            .unwrap_or_else(|| "recorded flow".to_string());
        to_playwright_ts(&title, &g.steps, g.truncated)
    }
}

/// Single-quoted JavaScript string literal.
pub fn js_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Escape text for use inside a JS regular expression source string.
fn regex_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if "\\^$.*+?()[]{}|/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Render steps as a `@playwright/test` TypeScript spec.
pub fn to_playwright_ts(title: &str, steps: &[Step], truncated: bool) -> String {
    let mut out = String::new();
    out.push_str("import { test, expect } from '@playwright/test';\n\n");
    out.push_str(&format!(
        "test({}, async ({{ page }}) => {{\n",
        js_str(title)
    ));
    if steps.is_empty() {
        out.push_str("  // (no steps were recorded)\n");
    }
    for s in steps {
        let line = match s {
            Step::Goto(u) => format!("await page.goto({});", js_str(u)),
            Step::Click { locator } => format!("await page.{locator}.click();"),
            Step::Fill { locator, text } => {
                format!("await page.{locator}.fill({});", js_str(text))
            }
            Step::Type { locator, text } => {
                format!("await page.{locator}.pressSequentially({});", js_str(text))
            }
            Step::Press { locator, key } => {
                format!("await page.{locator}.press({});", js_str(key))
            }
            Step::Select { locator, value } => {
                format!("await page.{locator}.selectOption({});", js_str(value))
            }
            Step::ExpectText(t) => format!(
                "await expect(page.getByText({}).first()).toBeVisible();",
                js_str(t)
            ),
            Step::ExpectUrl(u) => format!(
                "await expect(page).toHaveURL(new RegExp({}));",
                js_str(&regex_escape(u))
            ),
            // Comments may come from page-derived text: keep them on one line.
            Step::Comment(c) => format!("// {}", c.replace(['\n', '\r'], " ")),
        };
        out.push_str("  ");
        out.push_str(&line);
        out.push('\n');
    }
    if truncated {
        out.push_str("  // NOTE: recording stopped growing at the step limit; later steps were dropped.\n");
    }
    out.push_str("});\n");
    out
}

impl BrowserManager {
    /// Recommended Playwright locator (e.g. `getByRole('button', { name: 'Next' })`)
    /// for the first element matching a CSS selector.
    pub async fn locator_for_selector(&self, selector: &str) -> Result<String> {
        let expr = invocation(
            INSPECT_SCRIPT,
            &json!({ "targetSelector": selector, "includeHidden": true, "maxItems": 5000 }),
        );
        let v = self.eval_js(&expr).await?;
        locator_from_value(&v)
    }

    /// Same, for the element behind a snapshot `ref`.
    pub async fn locator_for_ref(&self, r: &str) -> Result<String> {
        let backend = {
            let refs = self.refs.lock().await;
            refs.resolve(r)
                .ok_or_else(|| anyhow!("unknown ref `{r}`"))?
        };
        self.with_page(|page| async move {
            let object_id = page
                .execute(
                    ResolveNodeParams::builder()
                        .backend_node_id(BackendNodeId::new(backend))
                        .build(),
                )
                .await
                .context("element no longer exists")?
                .result
                .object
                .object_id
                .ok_or_else(|| anyhow!("could not resolve element to a JS object"))?;
            let resp = page
                .execute(
                    CallFunctionOnParams::builder()
                        .object_id(object_id)
                        .function_declaration(INSPECT_SCRIPT.trim())
                        .argument(
                            CallArgument::builder()
                                .value(json!({
                                    "useThis": true,
                                    "includeHidden": true,
                                    "maxItems": 5000
                                }))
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
                .ok_or_else(|| anyhow!("locator script returned nothing"))?;
            locator_from_value(&v)
        })
        .await
    }
}

fn locator_from_value(v: &serde_json::Value) -> Result<String> {
    if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
        return Err(anyhow!("{e}"));
    }
    v.get("locator")
        .and_then(|l| l.as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no locator produced"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click(l: &str) -> Step {
        Step::Click {
            locator: l.to_string(),
        }
    }

    #[test]
    fn inactive_recorder_ignores_steps() {
        let r = Recorder::new();
        r.push(Step::Goto("https://x/".into()));
        assert_eq!(r.len(), 0);
        assert!(!r.is_active());
    }

    #[test]
    fn start_clears_and_stop_keeps_steps() {
        let r = Recorder::new();
        r.start(Some("flow".into()));
        r.push(Step::Goto("https://x/".into()));
        assert_eq!(r.stop(), 1);
        r.push(Step::Goto("https://y/".into())); // not recording any more
        assert_eq!(r.len(), 1);
        assert!(r.export(None).contains("'flow'"));
        r.start(None);
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn adjacent_fills_of_same_field_keep_only_the_last() {
        let r = Recorder::new();
        r.start(None);
        let loc = "getByLabel('Email')".to_string();
        r.push(Step::Fill { locator: loc.clone(), text: "a".into() });
        r.push(Step::Fill { locator: loc.clone(), text: "b".into() });
        r.push(Step::Fill { locator: "getByLabel('Name')".into(), text: "c".into() });
        r.push(Step::Fill { locator: loc, text: "d".into() });
        let ts = r.export(Some("t"));
        // a -> b were adjacent on the same field: only b survives.
        assert!(!ts.contains("fill('a')"));
        // Email, Name, Email: three legitimate steps, none removed.
        assert!(ts.contains("fill('b')") && ts.contains("fill('c')") && ts.contains("fill('d')"));
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn step_limit_is_enforced_and_noted() {
        let r = Recorder::new();
        r.start(None);
        for i in 0..(MAX_STEPS + 5) {
            r.push(Step::Comment(format!("s{i}")));
        }
        assert_eq!(r.len(), MAX_STEPS);
        assert!(r.export(None).contains("step limit"));
    }

    #[test]
    fn exports_every_step_kind() {
        let steps = vec![
            Step::Goto("http://x.test/a".into()),
            Step::Fill { locator: "getByLabel('Email')".into(), text: "a@b.co".into() },
            Step::Type { locator: "getByLabel('Q')".into(), text: "hi".into() },
            Step::Select { locator: "locator('select[name=\"size\"]')".into(), value: "M".into() },
            click("getByRole('button', { name: 'Next' })"),
            Step::Press { locator: "getByLabel('Q')".into(), key: "Enter".into() },
            Step::ExpectText("Saved".into()),
            Step::ExpectUrl("/done?x=1".into()),
            Step::Comment("note".into()),
        ];
        let ts = to_playwright_ts("my test", &steps, false);
        let expect = "\
import { test, expect } from '@playwright/test';

test('my test', async ({ page }) => {
  await page.goto('http://x.test/a');
  await page.getByLabel('Email').fill('a@b.co');
  await page.getByLabel('Q').pressSequentially('hi');
  await page.locator('select[name=\"size\"]').selectOption('M');
  await page.getByRole('button', { name: 'Next' }).click();
  await page.getByLabel('Q').press('Enter');
  await expect(page.getByText('Saved').first()).toBeVisible();
  await expect(page).toHaveURL(new RegExp('\\\\/done\\\\?x=1'));
  // note
});
";
        assert_eq!(ts, expect);
    }

    #[test]
    fn empty_recording_is_valid_ts() {
        let ts = to_playwright_ts("e", &[], false);
        assert!(ts.contains("no steps were recorded"));
        assert!(ts.trim_end().ends_with("});"));
    }

    #[test]
    fn js_str_escapes() {
        assert_eq!(js_str("it's"), r"'it\'s'");
        assert_eq!(js_str("a\\b"), r"'a\\b'");
        assert_eq!(js_str("l1\nl2"), r"'l1\nl2'");
        assert_eq!(js_str("日本語"), "'日本語'");
    }

    #[test]
    fn page_derived_text_cannot_break_out_of_the_spec() {
        // A malicious value tries to close the string / statement / comment.
        let steps = vec![
            Step::Fill { locator: "getByLabel('x')".into(), text: "');process.exit(1);//".into() },
            Step::Comment("line1\nawait evil();".into()),
        ];
        let ts = to_playwright_ts("t'); evil(); //", &steps, false);
        assert!(ts.contains(r"fill('\');process.exit(1);//')"));
        assert!(ts.contains("test('t\\'); evil(); //'"));
        assert!(!ts.contains("\nawait evil"));
    }
}
