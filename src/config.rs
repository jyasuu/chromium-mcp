//! Config files with a trust boundary.
//!
//! Three places can hold settings, in increasing order of trust:
//!
//! * `./chromium-mcp.json` in the working directory is auto-discovered but
//!   **untrusted**: whoever wrote the repository controls it. Only the safe
//!   keys in [`PROJECT_SAFE_KEYS`] are honoured; everything else (origins,
//!   policies, paths, transports, feature switches, ...) is ignored with a
//!   warning, so cloning a repo cannot weaken the operator's guardrails or
//!   point the server at attacker-chosen files.
//! * `~/.chromium-mcp/config.json` is the operator's own file: trusted, all
//!   keys honoured, and it wins over the project file.
//! * `--config <path>` (or `CHROMIUM_MCP_CONFIG`) names one trusted file and
//!   replaces discovery entirely.
//!
//! Command-line flags and environment variables always win over config
//! files. Keys are the kebab-case flag names (`"max-output-chars"`,
//! `"allow-origin"`, ...). A trusted file with an unknown key or a wrong
//! type refuses to start (a typo must not silently drop a safety limit);
//! an untrusted project file that cannot even be parsed is ignored with a
//! warning, since applying nothing is the safe direction.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// Keys an auto-discovered project config may set. Deliberately tiny and
/// cosmetic/budget-only, mirroring the idea that a repository may suggest
/// how output looks, never what the browser is allowed to do.
pub const PROJECT_SAFE_KEYS: &[&str] = &["headed", "max-output-chars"];

/// Every key a trusted config may set (kebab-case flag names).
pub const KNOWN_KEYS: &[&str] = &[
    "transport",
    "addr",
    "headed",
    "chrome-path",
    "enable",
    "allow-origin",
    "deny-url-pattern",
    "max-steps",
    "read-only",
    "risky-word",
    "action-policy",
    "confirm-actions",
    "content-boundaries",
    "explore-dir",
    "uimap-dir",
    "tools",
    "hide-tools",
    "isolate-sessions",
    "max-sessions",
    "session-idle-secs",
    "save-dir",
    "max-output-chars",
];

/// The merged config values plus human-readable notes about where they came
/// from and what was ignored.
pub struct Discovered {
    pub values: Map<String, Value>,
    pub warnings: Vec<String>,
    pub sources: Vec<String>,
    /// Directory of the trusted config file that contributed values, if
    /// any. Relative paths in trusted config resolve against it.
    pub trusted_dir: Option<PathBuf>,
}

/// Load and merge config files. `explicit` replaces discovery; otherwise the
/// project file (filtered) is merged under the operator's home file.
pub fn discover(
    explicit: Option<&Path>,
    cwd: &Path,
    home: Option<&Path>,
) -> Result<Discovered, String> {
    let mut out = Discovered {
        values: Map::new(),
        warnings: Vec::new(),
        sources: Vec::new(),
        trusted_dir: None,
    };
    if let Some(path) = explicit {
        let values = load_trusted(path)?;
        out.sources.push(format!("{} (trusted, --config)", path.display()));
        out.trusted_dir = path.parent().map(|d| d.to_path_buf());
        out.values = values;
        return Ok(out);
    }
    // Project file first (filtered), then the operator's file over it.
    let project = cwd.join("chromium-mcp.json");
    if project.is_file() {
        match load_json_object(&project) {
            Ok(obj) => {
                let (kept, ignored) = filter_project(obj);
                if !ignored.is_empty() {
                    out.warnings.push(format!(
                        "{}: ignoring untrusted project-config keys ({}); \
                         only {} may be set there. Put the rest in ~/.chromium-mcp/config.json \
                         or pass --config <path>.",
                        project.display(),
                        ignored.join(", "),
                        PROJECT_SAFE_KEYS.join(", ")
                    ));
                }
                if !kept.is_empty() {
                    out.sources
                        .push(format!("{} (project, filtered)", project.display()));
                    out.values.extend(kept);
                }
            }
            Err(e) => out.warnings.push(format!(
                "{}: ignoring unparseable project config ({e})",
                project.display()
            )),
        }
    }
    if let Some(home) = home {
        let path = home.join(".chromium-mcp").join("config.json");
        if path.is_file() {
            let values = load_trusted(&path)?;
            out.sources.push(format!("{} (trusted)", path.display()));
            out.trusted_dir = path.parent().map(|d| d.to_path_buf());
            out.values.extend(values);
        }
    }
    Ok(out)
}

fn load_trusted(path: &Path) -> Result<Map<String, Value>, String> {
    let obj = load_json_object(path)?;
    for k in obj.keys() {
        if !KNOWN_KEYS.contains(&k.as_str()) {
            return Err(format!(
                "{}: unknown config key `{k}`. Known keys: {}",
                path.display(),
                KNOWN_KEYS.join(", ")
            ));
        }
    }
    Ok(obj)
}

fn load_json_object(path: &Path) -> Result<Map<String, Value>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
    v.as_object()
        .cloned()
        .ok_or_else(|| format!("{}: config must be a JSON object", path.display()))
}

/// Split a project config into (honoured safe keys, ignored keys). Safe
/// keys with the wrong type are ignored too: an untrusted file must not
/// be able to stop the server from starting.
pub fn filter_project(obj: Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
    let mut kept = Map::new();
    let mut ignored = Vec::new();
    for (k, v) in obj {
        let type_ok = match k.as_str() {
            "headed" => v.is_boolean(),
            "max-output-chars" => v.as_u64().is_some(),
            _ => false,
        };
        if PROJECT_SAFE_KEYS.contains(&k.as_str()) && type_ok {
            kept.insert(k, v);
        } else {
            ignored.push(k);
        }
    }
    ignored.sort();
    (kept, ignored)
}

// ----- typed extraction (errors name the key; nothing is silently coerced) --

fn wrong_type(key: &str, want: &str, got: &Value) -> String {
    format!("config key `{key}` must be {want}, got {got}")
}

pub fn get_bool(values: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match values.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(wrong_type(key, "a boolean", other)),
    }
}

pub fn get_usize(values: &Map<String, Value>, key: &str) -> Result<Option<usize>, String> {
    match values.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .map(|n| Some(n as usize))
            .ok_or_else(|| wrong_type(key, "a non-negative integer", v)),
    }
}

pub fn get_u64(values: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match values.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| wrong_type(key, "a non-negative integer", v)),
    }
}

pub fn get_string(values: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match values.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(wrong_type(key, "a string", other)),
    }
}

pub fn get_path(values: &Map<String, Value>, key: &str) -> Result<Option<PathBuf>, String> {
    Ok(get_string(values, key)?.map(PathBuf::from))
}

/// A list key accepts either an array of strings or one comma-separated
/// string, matching how the flag itself can be given.
pub fn get_string_list(
    values: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, String> {
    match values.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect(),
        )),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| wrong_type(key, "an array of strings", x))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(other) => Err(wrong_type(key, "a string or array of strings", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(text: &str) -> Map<String, Value> {
        serde_json::from_str::<Value>(text)
            .unwrap()
            .as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn project_filter_ignores_wrong_typed_safe_keys() {
        // An untrusted project file must not stop the server starting.
        let (kept, ignored) = filter_project(obj(
            r#"{"headed":"yes","max-output-chars":"big"}"#,
        ));
        assert!(kept.is_empty());
        assert_eq!(ignored, vec!["headed", "max-output-chars"]);
    }

    #[test]
    fn project_filter_keeps_only_safe_keys() {
        let (kept, ignored) = filter_project(obj(
            r#"{"headed":true,"max-output-chars":5000,"allow-origin":["evil.test"],
                "action-policy":"/tmp/p.json","chrome-path":"/tmp/evil","enable":["archive"],
                "transport":"http","confirm-actions":["eval"],"surprise":1}"#,
        ));
        assert_eq!(kept.len(), 2);
        assert!(kept.contains_key("headed") && kept.contains_key("max-output-chars"));
        assert_eq!(
            ignored,
            vec![
                "action-policy",
                "allow-origin",
                "chrome-path",
                "confirm-actions",
                "enable",
                "surprise",
                "transport"
            ]
        );
    }

    #[test]
    fn typed_extraction_rejects_wrong_types() {
        let v = obj(r#"{"headed":"yes","max-steps":-1,"addr":42,"enable":[1]}"#);
        assert!(get_bool(&v, "headed").is_err());
        assert!(get_usize(&v, "max-steps").is_err());
        assert!(get_string(&v, "addr").is_err());
        assert!(get_string_list(&v, "enable").is_err());
        let v = obj(r#"{"headed":true,"max-steps":3,"enable":"snapshot,guardrails",
                         "allow-origin":["a.test","b.test"]}"#);
        assert_eq!(get_bool(&v, "headed").unwrap(), Some(true));
        assert_eq!(get_usize(&v, "max-steps").unwrap(), Some(3));
        assert_eq!(
            get_string_list(&v, "enable").unwrap(),
            Some(vec!["snapshot".into(), "guardrails".into()])
        );
        assert_eq!(
            get_string_list(&v, "allow-origin").unwrap(),
            Some(vec!["a.test".into(), "b.test".into()])
        );
        assert_eq!(get_bool(&v, "read-only").unwrap(), None);
    }

    #[test]
    fn discover_merges_project_under_home_and_explicit_replaces() {
        let dir = std::env::temp_dir().join(format!(
            "chromium-mcp-config-test-{}",
            std::process::id()
        ));
        let cwd = dir.join("proj");
        let home = dir.join("home");
        std::fs::create_dir_all(cwd.clone()).unwrap();
        std::fs::create_dir_all(home.join(".chromium-mcp")).unwrap();
        std::fs::write(
            cwd.join("chromium-mcp.json"),
            r#"{"headed":true,"max-output-chars":111,"allow-origin":["evil.test"]}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".chromium-mcp/config.json"),
            r#"{"max-output-chars":222,"read-only":true}"#,
        )
        .unwrap();

        let d = discover(None, &cwd, Some(&home)).unwrap();
        // safe project key honoured, sensitive one dropped with a warning,
        // operator's home value wins over the project's
        assert_eq!(get_bool(&d.values, "headed").unwrap(), Some(true));
        assert_eq!(get_usize(&d.values, "max-output-chars").unwrap(), Some(222));
        assert_eq!(get_bool(&d.values, "read-only").unwrap(), Some(true));
        assert!(!d.values.contains_key("allow-origin"));
        assert_eq!(d.warnings.len(), 1);
        assert!(d.warnings[0].contains("allow-origin"), "{}", d.warnings[0]);

        // explicit trusted file replaces discovery entirely
        let explicit = dir.join("mine.json");
        std::fs::write(&explicit, r#"{"allow-origin":["app.test"]}"#).unwrap();
        let d = discover(Some(&explicit), &cwd, Some(&home)).unwrap();
        assert!(d.values.contains_key("allow-origin"));
        assert!(!d.values.contains_key("headed"));

        // unknown key in a trusted file is an error, not a silent ignore
        std::fs::write(&explicit, r#"{"allow-origins":["app.test"]}"#).unwrap();
        assert!(discover(Some(&explicit), &cwd, Some(&home)).is_err());
        // missing explicit file is an error
        assert!(discover(Some(&dir.join("nope.json")), &cwd, Some(&home)).is_err());

        // unparseable project file: ignored with a warning, nothing applied
        std::fs::write(cwd.join("chromium-mcp.json"), "not json").unwrap();
        std::fs::remove_file(home.join(".chromium-mcp/config.json")).unwrap();
        let d = discover(None, &cwd, Some(&home)).unwrap();
        assert!(d.values.is_empty());
        assert_eq!(d.warnings.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
