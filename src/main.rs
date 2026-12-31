mod archive;
mod browser;
mod config;
mod console;
mod explore;
mod features;
mod guardrails;
mod locators;
mod network;
mod output;
mod record;
mod server;
mod server_features;
mod session;
mod sitemap;
mod snapshot;
mod snapshot_actions;
mod tabs;
mod uimap;

use std::net::SocketAddr;
use std::sync::Arc;

use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};
use rmcp::transport::stdio;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::StreamableHttpService;
use rmcp::ServiceExt;

use features::{Feature, Features, ToolProfile, ToolsConfig};
use guardrails::{ActionPolicy, GuardConfig};
use server::StoreDirs;
use server::{ChromiumServer, ServerConfig};

#[derive(Copy, Clone, Debug, ValueEnum)]
enum Transport {
    Stdio,
    Http,
}

/// MCP server exposing headless-Chrome browser automation (via chromiumoxide)
/// as tools, over either stdio or streamable-HTTP transport.
#[derive(Parser, Debug)]
#[command(name = "chromium-mcp", version, about)]
struct Args {
    /// Which MCP transport to serve on.
    #[arg(long, value_enum, default_value = "stdio")]
    transport: Transport,

    /// Address to bind when using --transport http.
    #[arg(long, default_value = "127.0.0.1:8787")]
    addr: SocketAddr,

    /// Run Chrome with a visible window instead of headless. Mostly useful
    /// for local debugging; headless is what you want on a server.
    /// `--headed=false` (or CHROMIUM_MCP_HEADED=false) overrides a config
    /// file that turns it on.
    #[arg(
        long,
        env = "CHROMIUM_MCP_HEADED",
        num_args = 0..=1,
        default_value_t = false,
        default_missing_value = "true",
        value_parser = clap::value_parser!(bool)
    )]
    headed: bool,

    /// Path to Chrome/Chromium binary. If omitted, auto-detects by looking
    /// for `google-chrome`, `google-chrome-stable`, `chromium`, or
    /// `chromium-browser` on PATH.
    #[arg(long = "chrome-path", env = "CHROME_PATH")]
    chrome_path: Option<String>,

    /// Opt-in feature groups to enable (comma separated or repeated). With
    /// none enabled the tool surface is exactly the original one.
    /// `snapshot`: compact accessibility-tree view + `click_ref`/`type_ref`.
    /// `all`: every feature.
    #[arg(
        long,
        env = "CHROMIUM_MCP_ENABLE",
        value_enum,
        value_delimiter = ',',
        num_args = 1..
    )]
    enable: Vec<Feature>,

    /// [guardrails] Origins the browser may talk to at all: documents,
    /// sub-resources, fetch/XHR, WebSocket, EventSource and sendBeacon are
    /// all fenced (WebRTC is disabled). Repeatable or comma separated.
    /// Forms: `https://app.test` (exact origin), `app.test` (host),
    /// `*.app.test` (domain + subdomains). Include CDN/font origins the
    /// site needs. Requires `--enable guardrails`.
    #[arg(long, env = "CHROMIUM_MCP_ALLOW_ORIGIN", value_delimiter = ',')]
    allow_origin: Vec<String>,

    /// [guardrails] URL patterns that may never be requested, documents or
    /// sub-resources (`*` wildcard; without `*` a substring match).
    /// Requires `--enable guardrails`.
    #[arg(long, env = "CHROMIUM_MCP_DENY_URL_PATTERN", value_delimiter = ',')]
    deny_url_pattern: Vec<String>,

    /// [guardrails] Maximum number of action calls (navigate, click, type,
    /// eval_js, ...). 0 = unlimited. Requires `--enable guardrails`.
    #[arg(long, env = "CHROMIUM_MCP_MAX_STEPS")]
    max_steps: Option<usize>,

    /// [guardrails] Disable clicking, typing, `eval_js` and WebMCP calls.
    /// Requires `--enable guardrails`.
    #[arg(long, env = "CHROMIUM_MCP_READ_ONLY")]
    read_only: bool,

    /// [guardrails] Extra words that mark a click as destructive (added to the
    /// built-in list). Requires `--enable guardrails`.
    #[arg(long, env = "CHROMIUM_MCP_RISKY_WORD", value_delimiter = ',')]
    risky_word: Vec<String>,

    /// [guardrails] Static action policy JSON file:
    /// `{"default":"allow","deny":["eval","file_write"]}` or
    /// `{"default":"deny","allow":["navigate","snapshot","get"]}`. Entries
    /// are action categories (navigate, click, fill, eval, webmcp, snapshot,
    /// get, network, wait, file_write, record, tab, close, confirm) or
    /// single tool names. Denied actions never run. Requires
    /// `--enable guardrails`.
    #[arg(long, env = "CHROMIUM_MCP_ACTION_POLICY")]
    action_policy: Option<std::path::PathBuf>,

    /// [guardrails] Action categories (or single tools) that need a
    /// `guardrails_confirm` approval before each single use, comma
    /// separated, e.g. `eval,file_write`. Requires `--enable guardrails`.
    #[arg(long, env = "CHROMIUM_MCP_CONFIRM_ACTIONS", value_delimiter = ',')]
    confirm_actions: Vec<String>,

    /// Wrap page-sourced output (get_content, get_text, eval_js, snapshot,
    /// console_log, ...) in boundary markers carrying a random per-process
    /// nonce, so page text cannot forge trusted tool output.
    #[arg(long, env = "CHROMIUM_MCP_CONTENT_BOUNDARIES")]
    content_boundaries: bool,

    /// Trusted config file (JSON, kebab-case flag names as keys). Replaces
    /// config discovery: without it, `./chromium-mcp.json` is auto-discovered
    /// but only its safe keys (`headed`, `max-output-chars`) are honoured,
    /// and `~/.chromium-mcp/config.json` is trusted. Flags and environment
    /// variables always win over config files.
    #[arg(long, env = "CHROMIUM_MCP_CONFIG")]
    config: Option<std::path::PathBuf>,

    /// [explore] Also write every exploration (index.md, sitemap.json,
    /// pages/*.md) below this directory. Requires `--enable explore`.
    #[arg(long, env = "CHROMIUM_MCP_EXPLORE_DIR")]
    explore_dir: Option<std::path::PathBuf>,

    /// [uimap] Directory holding the UI maps (`<name>.json` + `<name>.md`).
    /// Default: `./ui-map`. Requires `--enable uimap`.
    #[arg(long, env = "CHROMIUM_MCP_UIMAP_DIR")]
    uimap_dir: Option<std::path::PathBuf>,

    /// Tool preset that hides core tools to shrink the tool list (tool
    /// descriptions cost tokens): `full` (default), `explore` (hides pdf,
    /// screenshot, webmcp_*, and get_content when `snapshot`/`locators` is
    /// enabled), `minimal` (also hides eval_js).
    #[arg(long, value_enum, default_value_t = ToolProfile::Full, env = "CHROMIUM_MCP_TOOLS")]
    tools: ToolProfile,

    /// Extra tool names to hide, comma separated (e.g. `pdf,screenshot`).
    #[arg(long, env = "CHROMIUM_MCP_HIDE_TOOLS", value_delimiter = ',')]
    hide_tools: Vec<String>,

    /// [http] Give every MCP session its own Chrome (own cookies, tabs, logs,
    /// recorder and step budget) instead of sharing one browser and tab.
    /// Costs one Chrome process per session; see --max-sessions and
    /// --session-idle-secs. Only for `--transport http`.
    #[arg(long, env = "CHROMIUM_MCP_ISOLATE_SESSIONS")]
    isolate_sessions: bool,

    /// [isolate] Maximum concurrent sessions; further ones are refused.
    #[arg(long, env = "CHROMIUM_MCP_MAX_SESSIONS")]
    max_sessions: Option<usize>,

    /// [isolate] Close a session's Chrome after this many idle seconds (it
    /// restarts on the next call; never closed while a call is running).
    /// 0 = never. Default 900.
    #[arg(long, env = "CHROMIUM_MCP_SESSION_IDLE_SECS")]
    session_idle_secs: Option<u64>,

    /// [archive] Directory `save_mhtml` writes to. Default: a
    /// `chromium-mcp-saves` folder in the system temp directory. Requires
    /// `--enable archive`.
    #[arg(long, env = "CHROMIUM_MCP_SAVE_DIR")]
    save_dir: Option<std::path::PathBuf>,

    /// Cap the text returned by `get_content` / `get_text` / `eval_js` (and the
    /// default size of `snapshot`) to this many characters. 0 = unlimited.
    #[arg(long, env = "CHROMIUM_MCP_MAX_OUTPUT_CHARS", default_value_t = 0)]
    max_output_chars: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Parse via ArgMatches so config files can tell which values came from
    // the command line / environment (those always win) and which are
    // still defaults a config file may fill in.
    let matches = Args::command().get_matches();
    let mut args = Args::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    // Always log to stderr: stdout is reserved for the MCP stdio transport's
    // JSON-RPC traffic.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    // Config files (see config.rs for the trust rules).
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let discovered = config::discover(args.config.as_deref(), &cwd, home.as_deref())
        .map_err(anyhow::Error::msg)?;
    for w in &discovered.warnings {
        tracing::warn!("{w}");
    }
    if !discovered.sources.is_empty() {
        tracing::info!("config: {}", discovered.sources.join("; "));
    }
    apply_config(&mut args, &matches, &discovered).map_err(anyhow::Error::msg)?;

    let headless = !args.headed;
    if args.isolate_sessions && !matches!(args.transport, Transport::Http) {
        anyhow::bail!("--isolate-sessions only applies to `--transport http`");
    }
    if !args.isolate_sessions && (args.max_sessions.is_some() || args.session_idle_secs.is_some()) {
        anyhow::bail!("--max-sessions / --session-idle-secs have no effect without `--isolate-sessions`");
    }
    let features = Features::from_list(&args.enable);
    // A safety limit that is silently ignored is worse than none: refuse to
    // start if guardrail options were given but the feature is off.
    let guard_flags_given = !args.allow_origin.is_empty()
        || !args.deny_url_pattern.is_empty()
        || args.max_steps.is_some()
        || args.read_only
        || !args.risky_word.is_empty()
        || args.action_policy.is_some()
        || !args.confirm_actions.is_empty();
    if guard_flags_given && !features.has(Feature::Guardrails) {
        anyhow::bail!(
            "--allow-origin / --deny-url-pattern / --max-steps / --read-only / --risky-word / \
             --action-policy / --confirm-actions have no effect unless the feature is enabled: \
             add `--enable guardrails`"
        );
    }
    let action_policy = match &args.action_policy {
        None => None,
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| {
                anyhow::anyhow!("cannot read --action-policy {}: {e}", path.display())
            })?;
            Some(
                ActionPolicy::parse_json(&text, &format!("--action-policy {}", path.display()))
                    .map_err(anyhow::Error::msg)?,
            )
        }
    };
    let guard_cfg = GuardConfig {
        allow_origins: args.allow_origin.clone(),
        deny_url_patterns: args.deny_url_pattern.clone(),
        max_steps: args.max_steps.unwrap_or(0),
        read_only: args.read_only,
        extra_risky_words: args.risky_word.clone(),
        action_policy,
        confirm_actions: args.confirm_actions.clone(),
    };
    guard_cfg.validate().map_err(anyhow::Error::msg)?;
    if args.explore_dir.is_some() && !features.has(Feature::Explore) {
        anyhow::bail!("--explore-dir has no effect unless you add `--enable explore`");
    }
    if args.uimap_dir.is_some() && !features.has(Feature::Uimap) {
        anyhow::bail!("--uimap-dir has no effect unless you add `--enable uimap`");
    }
    if args.save_dir.is_some() && !features.has(Feature::Archive) {
        anyhow::bail!("--save-dir has no effect unless you add `--enable archive`");
    }
    let dirs = StoreDirs {
        save: args
            .save_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("chromium-mcp-saves")),
        explore: args.explore_dir.clone(),
        uimap: args
            .uimap_dir
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("ui-map")),
    };
    // Hiding a tool that does not exist is almost certainly a typo: say so.
    let known = ChromiumServer::all_tool_names(&features);
    for name in &args.hide_tools {
        if !known.iter().any(|k| k == name) {
            anyhow::bail!(
                "--hide-tools: unknown tool `{name}`. Tools available with the current --enable: {}",
                known.join(", ")
            );
        }
    }
    let cfg = ServerConfig::build(features, args.max_output_chars, guard_cfg, dirs)
        .with_tools(ToolsConfig {
            profile: args.tools,
            hide: args.hide_tools.clone(),
        })
        .with_content_boundaries(args.content_boundaries);
    if args.content_boundaries {
        tracing::info!("content boundaries: on (page output wrapped in nonce markers)");
    }
    if !cfg.features.is_empty() {
        tracing::info!("enabled features: {}", cfg.features.names().join(", "));
    }

    match args.transport {
        Transport::Stdio => run_stdio(headless, args.chrome_path, cfg).await,
        Transport::Http => {
            let iso = args.isolate_sessions.then(|| Isolation {
                max_sessions: args.max_sessions.unwrap_or(8),
                idle: std::time::Duration::from_secs(args.session_idle_secs.unwrap_or(900)),
            });
            run_http(headless, args.addr, args.chrome_path, cfg, iso).await
        }
    }
}

/// Fill still-default argument values from config files. A value that came
/// from the command line or the environment is never overridden.
fn apply_config(
    args: &mut Args,
    matches: &clap::ArgMatches,
    discovered: &config::Discovered,
) -> Result<(), String> {
    let values = &discovered.values;
    // Relative paths from a trusted config resolve against that file's
    // directory, never the cwd: a repository must not be able to swap in
    // its own policy.json / chrome binary by name.
    let resolve_path = |p: std::path::PathBuf| -> std::path::PathBuf {
        match (&discovered.trusted_dir, p.is_absolute()) {
            (Some(dir), false) => dir.join(p),
            _ => p,
        }
    };
    use clap::parser::ValueSource;
    let from_config = |id: &str| {
        matches!(
            matches.value_source(id),
            None | Some(ValueSource::DefaultValue)
        )
    };
    macro_rules! set {
        ($id:literal, $key:literal, $get:expr, $field:ident) => {
            if from_config($id) {
                if let Some(v) = $get(values, $key)? {
                    args.$field = v;
                }
            }
        };
    }
    if from_config("transport") {
        if let Some(v) = config::get_string(values, "transport")? {
            args.transport = Transport::from_str(&v, true)
                .map_err(|_| format!("config key `transport`: unknown value `{v}` (stdio, http)"))?;
        }
    }
    if from_config("addr") {
        if let Some(v) = config::get_string(values, "addr")? {
            args.addr = v
                .parse()
                .map_err(|_| format!("config key `addr`: invalid socket address `{v}`"))?;
        }
    }
    set!("headed", "headed", config::get_bool, headed);
    if from_config("chrome_path") {
        if let Some(v) = config::get_string(values, "chrome-path")? {
            args.chrome_path = Some(resolve_path(std::path::PathBuf::from(v)).display().to_string());
        }
    }
    if from_config("enable") {
        if let Some(list) = config::get_string_list(values, "enable")? {
            args.enable = list
                .iter()
                .map(|v| {
                    Feature::from_str(v, true)
                        .map_err(|_| format!("config key `enable`: unknown feature `{v}`"))
                })
                .collect::<Result<Vec<_>, _>>()?;
        }
    }
    set!("allow_origin", "allow-origin", config::get_string_list, allow_origin);
    set!(
        "deny_url_pattern",
        "deny-url-pattern",
        config::get_string_list,
        deny_url_pattern
    );
    if from_config("max_steps") {
        if let Some(v) = config::get_usize(values, "max-steps")? {
            args.max_steps = Some(v);
        }
    }
    set!("read_only", "read-only", config::get_bool, read_only);
    set!("risky_word", "risky-word", config::get_string_list, risky_word);
    if from_config("action_policy") {
        if let Some(v) = config::get_path(values, "action-policy")? {
            args.action_policy = Some(resolve_path(v));
        }
    }
    set!(
        "confirm_actions",
        "confirm-actions",
        config::get_string_list,
        confirm_actions
    );
    set!(
        "content_boundaries",
        "content-boundaries",
        config::get_bool,
        content_boundaries
    );
    if from_config("explore_dir") {
        if let Some(v) = config::get_path(values, "explore-dir")? {
            args.explore_dir = Some(resolve_path(v));
        }
    }
    if from_config("uimap_dir") {
        if let Some(v) = config::get_path(values, "uimap-dir")? {
            args.uimap_dir = Some(resolve_path(v));
        }
    }
    if from_config("tools") {
        if let Some(v) = config::get_string(values, "tools")? {
            args.tools = ToolProfile::from_str(&v, true).map_err(|_| {
                format!("config key `tools`: unknown value `{v}` (full, explore, minimal)")
            })?;
        }
    }
    set!("hide_tools", "hide-tools", config::get_string_list, hide_tools);
    set!(
        "isolate_sessions",
        "isolate-sessions",
        config::get_bool,
        isolate_sessions
    );
    if from_config("max_sessions") {
        if let Some(v) = config::get_usize(values, "max-sessions")? {
            args.max_sessions = Some(v);
        }
    }
    if from_config("session_idle_secs") {
        if let Some(v) = config::get_u64(values, "session-idle-secs")? {
            args.session_idle_secs = Some(v);
        }
    }
    if from_config("save_dir") {
        if let Some(v) = config::get_path(values, "save-dir")? {
            args.save_dir = Some(resolve_path(v));
        }
    }
    set!(
        "max_output_chars",
        "max-output-chars",
        config::get_usize,
        max_output_chars
    );
    Ok(())
}

async fn run_stdio(
    headless: bool,
    chrome_path: Option<String>,
    cfg: ServerConfig,
) -> anyhow::Result<()> {
    tracing::info!("starting chromium-mcp on stdio (headless={headless})");
    let server = ChromiumServer::new(headless, chrome_path, cfg);
    let browser = server.browser_handle();
    let service = server
        .serve(stdio())
        .await
        .inspect_err(|e| tracing::error!("serving error: {e:?}"))?;
    // Whichever comes first — the client disconnecting (stdin EOF/pipe
    // close) or Ctrl+C — make sure Chrome (and its profile dir) gets
    // cleaned up instead of left as an orphaned process.
    tokio::select! {
        result = service.waiting() => { result?; }
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("received ctrl-c, shutting down");
        }
    }
    let _ = browser.close().await;
    Ok(())
}

/// Settings of `--isolate-sessions`.
struct Isolation {
    max_sessions: usize,
    idle: std::time::Duration,
}

async fn run_http(
    headless: bool,
    addr: SocketAddr,
    chrome_path: Option<String>,
    cfg: ServerConfig,
    isolation: Option<Isolation>,
) -> anyhow::Result<()> {
    // Default: one browser shared by every HTTP session, so `navigate` in one
    // call and `click`/`screenshot` in the next operate on the same tab even
    // if the client opens a new session per call.
    let shared = isolation
        .is_none()
        .then(|| Arc::new(cfg.make_browser(headless, chrome_path.clone())));
    let shared_for_shutdown = shared.clone();
    let slots = isolation
        .as_ref()
        .map(|i| session::SessionSlots::new(i.max_sessions));
    let slots_for_shutdown = slots.clone();

    let service = StreamableHttpService::new(
        move || match (&shared, &isolation, &slots) {
            (Some(browser), _, _) => Ok(ChromiumServer::with_shared_browser(browser.clone(), cfg.clone())),
            (None, Some(iso), Some(slots)) => {
                let slot = slots.try_acquire().ok_or_else(|| {
                    std::io::Error::other(format!(
                        "session limit reached ({} concurrent sessions); close one or raise --max-sessions",
                        slots.max()
                    ))
                })?;
                let session_cfg = cfg.for_session();
                let browser = Arc::new(session_cfg.make_browser(headless, chrome_path.clone()));
                session::spawn_reaper(Arc::downgrade(&browser), iso.idle);
                let lease = session::SessionLease::new(slots, slot, browser.clone());
                tracing::info!("new isolated session ({} of {})", slots.in_use(), slots.max());
                Ok(ChromiumServer::with_shared_browser(browser, session_cfg).with_lease(lease))
            }
            _ => Err(std::io::Error::other("invalid server state")),
        },
        LocalSessionManager::default().into(),
        Default::default(),
    );

    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(
        "chromium-mcp listening on http://{addr}/mcp (headless={headless}, {})",
        if slots_for_shutdown.is_some() { "isolated sessions" } else { "shared browser" }
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    if let Some(b) = shared_for_shutdown {
        let _ = b.close().await;
    }
    if let Some(s) = slots_for_shutdown {
        s.close_all().await;
    }
    Ok(())
}
