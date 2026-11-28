mod browser;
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
mod sitemap;
mod snapshot;
mod snapshot_actions;
mod tabs;
mod uimap;

use std::net::SocketAddr;
use std::sync::Arc;

use clap::{Parser, ValueEnum};
use rmcp::transport::stdio;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::StreamableHttpService;
use rmcp::ServiceExt;

use features::{Feature, Features, ToolProfile, ToolsConfig};
use guardrails::GuardConfig;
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
    #[arg(long, default_value_t = false)]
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

    /// [guardrails] Origins the browser may load documents from. Repeatable or
    /// comma separated. Forms: `https://app.test` (exact origin), `app.test`
    /// (host), `*.app.test` (domain + subdomains). Requires
    /// `--enable guardrails`.
    #[arg(long, env = "CHROMIUM_MCP_ALLOW_ORIGIN", value_delimiter = ',')]
    allow_origin: Vec<String>,

    /// [guardrails] URL patterns that may never be loaded (`*` wildcard;
    /// without `*` a substring match). Requires `--enable guardrails`.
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

    /// Cap the text returned by `get_content` / `get_text` / `eval_js` (and the
    /// default size of `snapshot`) to this many characters. 0 = unlimited.
    #[arg(long, env = "CHROMIUM_MCP_MAX_OUTPUT_CHARS", default_value_t = 0)]
    max_output_chars: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    // Always log to stderr: stdout is reserved for the MCP stdio transport's
    // JSON-RPC traffic.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let headless = !args.headed;
    let features = Features::from_list(&args.enable);
    let guard_cfg = GuardConfig {
        allow_origins: args.allow_origin.clone(),
        deny_url_patterns: args.deny_url_pattern.clone(),
        max_steps: args.max_steps.unwrap_or(0),
        read_only: args.read_only,
        extra_risky_words: args.risky_word.clone(),
    };
    // A safety limit that is silently ignored is worse than none: refuse to
    // start if guardrail options were given but the feature is off.
    let guard_flags_given = !args.allow_origin.is_empty()
        || !args.deny_url_pattern.is_empty()
        || args.max_steps.is_some()
        || args.read_only
        || !args.risky_word.is_empty();
    if guard_flags_given && !features.has(Feature::Guardrails) {
        anyhow::bail!(
            "--allow-origin / --deny-url-pattern / --max-steps / --read-only / --risky-word \
             have no effect unless the feature is enabled: add `--enable guardrails`"
        );
    }
    if args.explore_dir.is_some() && !features.has(Feature::Explore) {
        anyhow::bail!("--explore-dir has no effect unless you add `--enable explore`");
    }
    if args.uimap_dir.is_some() && !features.has(Feature::Uimap) {
        anyhow::bail!("--uimap-dir has no effect unless you add `--enable uimap`");
    }
    let dirs = StoreDirs {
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
    let cfg = ServerConfig::build(features, args.max_output_chars, guard_cfg, dirs).with_tools(
        ToolsConfig {
            profile: args.tools,
            hide: args.hide_tools.clone(),
        },
    );
    if !cfg.features.is_empty() {
        tracing::info!("enabled features: {}", cfg.features.names().join(", "));
    }

    match args.transport {
        Transport::Stdio => run_stdio(headless, args.chrome_path, cfg).await,
        Transport::Http => run_http(headless, args.addr, args.chrome_path, cfg).await,
    }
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

async fn run_http(
    headless: bool,
    addr: SocketAddr,
    chrome_path: Option<String>,
    cfg: ServerConfig,
) -> anyhow::Result<()> {
    // One browser shared by every HTTP session, so `navigate` in one call
    // and `click`/`screenshot` in the next operate on the same tab.
    let browser = Arc::new(cfg.make_browser(headless, chrome_path));
    let browser_for_shutdown = browser.clone();

    let service = StreamableHttpService::new(
        move || Ok(ChromiumServer::with_shared_browser(browser.clone(), cfg.clone())),
        LocalSessionManager::default().into(),
        Default::default(),
    );

    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("chromium-mcp listening on http://{addr}/mcp (headless={headless})");

    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    let _ = browser_for_shutdown.close().await;
    Ok(())
}
