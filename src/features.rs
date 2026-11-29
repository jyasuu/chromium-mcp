//! Opt-in feature flags.
//!
//! Every feature beyond the original tool surface is disabled by default, so
//! a plain `chromium-mcp` behaves (and lists tools) exactly as before. A
//! feature that is not enabled contributes no tools to `tools/list`, which
//! also means its tool descriptions cost no tokens.

use std::collections::BTreeSet;

use clap::ValueEnum;

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Feature {
    /// Enable every feature below.
    All,
    /// `snapshot`, `click_ref`, `type_ref`: compact accessibility-tree view of
    /// the page plus ref-based actions.
    Snapshot,
    /// `network_log`, `network_get_body`: XHR/fetch request log.
    Network,
    /// `guardrails_status`, `guardrails_confirm` plus origin allow-list,
    /// step budget, read-only mode and risky-action confirmation.
    Guardrails,
    /// `inspect_locators`, `get_content_clean`: element dictionary with
    /// recommended Playwright locators, and slimmed-down HTML.
    Locators,
    /// `record_start`, `record_stop`, `record_assert`, `export_playwright_test`:
    /// turn an exploration into a Playwright spec.
    Record,
    /// `explore`, `explore_get`: deterministic site crawl into a compact map.
    Explore,
    /// `uimap_save`, `uimap_get`: per-page knowledge base that detects drift.
    Uimap,
    /// `wait_for`, `console_log`: tools for dynamic pages (wait for text /
    /// element / URL / network idle; read console messages and page errors).
    Observe,
    /// `tab_new`, `tab_list`, `tab_switch`, `tab_close`: several tabs; all
    /// other tools act on the current one.
    Tabs,
    /// `save_mhtml`: save the current page as a single-file MHTML on the
    /// server's disk.
    Archive,
}

/// Presets that hide core tools to shrink the tool list (tool descriptions
/// cost tokens on every request). They only ever *hide* tools of the original
/// surface; they never enable anything.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum, Default)]
pub enum ToolProfile {
    /// Nothing hidden (default).
    #[default]
    Full,
    /// For agents that explore: hides `pdf`, `screenshot`, `webmcp_*`, and the
    /// raw-HTML `get_content` when `snapshot` or `locators` offers a cheaper
    /// view.
    Explore,
    /// Smallest useful set: like `explore`, also hides `eval_js`.
    Minimal,
}

impl ToolProfile {
    /// Core tools this profile hides, given the enabled features.
    pub fn hidden(self, features: &Features) -> Vec<&'static str> {
        let cheaper_view = features.has(Feature::Snapshot) || features.has(Feature::Locators);
        let mut h: Vec<&'static str> = match self {
            ToolProfile::Full => return Vec::new(),
            ToolProfile::Explore | ToolProfile::Minimal => {
                vec!["pdf", "screenshot", "webmcp_list_tools", "webmcp_call_tool"]
            }
        };
        if cheaper_view {
            h.push("get_content");
        }
        if self == ToolProfile::Minimal {
            h.push("eval_js");
        }
        h
    }
}

/// Which tools to hide: a preset plus explicit names.
#[derive(Clone, Debug, Default)]
pub struct ToolsConfig {
    pub profile: ToolProfile,
    pub hide: Vec<String>,
}

/// The resolved set of enabled features (with `all` already expanded).
#[derive(Clone, Debug, Default)]
pub struct Features {
    enabled: BTreeSet<Feature>,
}

impl Features {
    /// Every concrete feature (i.e. everything except the `All` alias).
    const CONCRETE: &'static [Feature] = &[Feature::Snapshot, Feature::Network, Feature::Guardrails, Feature::Locators, Feature::Record, Feature::Explore, Feature::Uimap, Feature::Observe, Feature::Tabs, Feature::Archive];

    pub fn from_list(list: &[Feature]) -> Self {
        let mut enabled = BTreeSet::new();
        for f in list {
            match f {
                Feature::All => enabled.extend(Self::CONCRETE.iter().copied()),
                other => {
                    enabled.insert(*other);
                }
            }
        }
        Self { enabled }
    }

    pub fn has(&self, feature: Feature) -> bool {
        self.enabled.contains(&feature)
    }

    pub fn is_empty(&self) -> bool {
        self.enabled.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.enabled
            .iter()
            .filter_map(|f| f.to_possible_value())
            .map(|v| v.get_name().to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_hide_only_what_they_promise() {
        let none = Features::default();
        assert!(ToolProfile::Full.hidden(&Features::from_list(&[Feature::All])).is_empty());
        let e = ToolProfile::Explore.hidden(&none);
        assert_eq!(e, vec!["pdf", "screenshot", "webmcp_list_tools", "webmcp_call_tool"]);
        // get_content is only hidden when a cheaper way to read the page exists
        let snap = Features::from_list(&[Feature::Snapshot]);
        assert!(ToolProfile::Explore.hidden(&snap).contains(&"get_content"));
        let loc = Features::from_list(&[Feature::Locators]);
        assert!(ToolProfile::Explore.hidden(&loc).contains(&"get_content"));
        assert!(!ToolProfile::Explore.hidden(&Features::from_list(&[Feature::Network])).contains(&"get_content"));
        assert!(!ToolProfile::Explore.hidden(&snap).contains(&"eval_js"));
        assert!(ToolProfile::Minimal.hidden(&none).contains(&"eval_js"));
        assert!(ToolProfile::Minimal.hidden(&snap).contains(&"get_content"));
    }

    #[test]
    fn default_is_empty() {
        let f = Features::default();
        assert!(f.is_empty());
        assert!(!f.has(Feature::Snapshot));
    }

    #[test]
    fn all_expands_to_every_concrete_feature() {
        let f = Features::from_list(&[Feature::All]);
        assert!(f.has(Feature::Snapshot));
        assert!(!f.has(Feature::All));
        assert!(f.has(Feature::Network));
        assert!(f.has(Feature::Guardrails));
        assert!(f.has(Feature::Locators));
        assert!(f.has(Feature::Record));
        assert!(f.has(Feature::Explore));
        assert!(f.has(Feature::Uimap));
        assert!(f.has(Feature::Observe));
        assert!(f.has(Feature::Tabs));
        assert!(f.has(Feature::Archive));
        assert_eq!(f.names(), vec!["snapshot", "network", "guardrails", "locators", "record", "explore", "uimap", "observe", "tabs", "archive"]);
    }

    #[test]
    fn explicit_list() {
        let f = Features::from_list(&[Feature::Snapshot, Feature::Snapshot]);
        assert!(f.has(Feature::Snapshot));
        assert_eq!(f.names().len(), 1);
    }
}
