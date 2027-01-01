mod config;
mod lsp;
mod mcp;
mod paths;
mod pty;
mod rest;
mod tools;
mod watch;
mod ws;

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_server::accept::NoDelayAcceptor;
use axum_server::Handle;
use clap::Parser;
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::signal;

#[derive(Embed)]
#[folder = "ui/dist/"]
struct Assets;

use config::{AppConfig, ConfigResponse};
use ws::AppState;

const VERSION: &str = env!("CARGO_PKG_VERSION");

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(
    name    = "hterm",
    about   = "Share your terminal over the web",
    version = VERSION,
)]
struct Cli {
    // ── Network ───────────────────────────────────────────────────────────────
    /// TCP port to listen on (default: 7681, 0 = random)
    #[arg(short = 'p', long = "port")]
    port: Option<u16>,

    /// Host/interface to bind; accepts IPv4, IPv6 (e.g. `::` or `::1`),
    /// or a hostname
    #[arg(short = 'H', long = "host")]
    host: Option<String>,

    /// Bind to a Unix domain socket instead of TCP (Linux/macOS only).
    /// Overrides --host, --port, and --ssl.
    #[arg(short = 'i', long = "interface")]
    unix_socket: Option<String>,

    // ── Shell ─────────────────────────────────────────────────────────────────
    /// Shell executable (default: $SHELL or /bin/bash)
    #[arg(long)]
    shell: Option<String>,

    /// Working directory for the shell
    #[arg(short = 'w', long = "cwd")]
    cwd: Option<String>,

    /// TERM environment variable reported to the shell
    #[arg(short = 'T', long = "terminal-type")]
    terminal_type: Option<String>,

    // ── Access control ────────────────────────────────────────────────────────
    /// Allow terminal input, file writes and command execution
    #[arg(short = 'W', long = "writable")]
    writable: bool,

    /// Force read-only mode (overrides -W and config)
    #[arg(short = 'R', long = "readonly")]
    readonly: bool,

    /// Maximum concurrent clients (0 = unlimited)
    #[arg(short = 'm', long = "max-clients")]
    max_clients: Option<u32>,

    /// Accept only one client and exit on disconnection
    #[arg(short = 'o', long = "once")]
    once: bool,

    /// Exit when the last client disconnects
    #[arg(short = 'q', long = "exit-no-conn")]
    exit_no_conn: bool,

    /// Also reject WebSocket upgrades without an Origin header (cross-origin
    /// upgrades are always rejected)
    #[arg(short = 'O', long = "check-origin")]
    check_origin: bool,

    /// HTTP Basic Auth credential (username:password)
    #[arg(short = 'c', long = "credential")]
    credential: Option<String>,

    /// HTTP header name for reverse-proxy auth (e.g. X-Remote-User).
    /// When set, a non-blank value in this header (injected by an upstream
    /// proxy) authenticates the request; Basic Auth is skipped entirely. The
    /// Host guard stays on, so pass the proxy's public name with --allowed-host
    #[arg(short = 'A', long = "auth-header")]
    auth_header: Option<String>,

    /// Accept this Host name without Basic auth, and WebSocket upgrades from
    /// pages on it (repeatable); loopback names and IPs are always accepted as Host
    #[arg(long = "allowed-host")]
    allowed_hosts: Vec<String>,

    /// Let pages on this origin (e.g. http://localhost:8080) show the terminal in
    /// a frame (repeatable); by default only hterm's own pages can
    #[arg(long = "frame-ancestor", value_name = "ORIGIN")]
    frame_ancestors: Vec<String>,

    /// Allow clients to pass extra shell arguments via ?arg=value in the URL
    /// (ignored without --writable)
    #[arg(short = 'a', long = "url-arg")]
    url_arg: bool,

    // ── Routing ───────────────────────────────────────────────────────────────
    /// URL base-path for reverse-proxy deployments (e.g. /terminal)
    #[arg(short = 'b', long = "base-path")]
    base_path: Option<String>,

    /// Custom index.html path
    #[arg(short = 'I', long = "index")]
    index: Option<String>,

    /// WebSocket ping interval in seconds (0 = no pings)
    #[arg(short = 'P', long = "ping-interval")]
    ping_interval: Option<u64>,

    // ── Privilege drop ────────────────────────────────────────────────────────
    /// Drop to this numeric user ID in each spawned shell child
    #[arg(short = 'u', long = "uid")]
    uid: Option<u32>,

    /// Drop to this numeric group ID in each spawned shell child
    #[arg(short = 'g', long = "gid")]
    gid: Option<u32>,

    // ── TLS ───────────────────────────────────────────────────────────────────
    /// Enable TLS (requires --ssl-cert and --ssl-key)
    #[arg(short = 'S', long)]
    ssl: bool,

    /// TLS certificate file (PEM)
    #[arg(short = 'C', long = "ssl-cert")]
    ssl_cert: Option<String>,

    /// TLS private key file (PEM)
    #[arg(short = 'K', long = "ssl-key")]
    ssl_key: Option<String>,

    // ── Misc ──────────────────────────────────────────────────────────────────
    /// Enable debug-level logging
    #[arg(short = 'd', long)]
    debug: bool,

    /// Config file (default: config.json, if it exists)
    #[arg(long)]
    config: Option<String>,

    /// Optional command to run instead of the configured shell (positional)
    #[arg(trailing_var_arg = true)]
    command: Vec<String>,
}

// ── Entry point ───────────────────────────────────────────────────────────────

// `current_thread`: one OS thread, one event loop.  All async awaits yield
// cooperatively; many concurrent sessions are handled without parallelism.
// The bottleneck is PTY I/O, not CPU, so extra worker threads add only
// context-switch overhead.
//
// For 50+ simultaneous heavy sessions, change to:
//   #[tokio::main(flavor = "multi_thread", worker_threads = 2)]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();

    // ── Logging ───────────────────────────────────────────────────────────────
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(if cli.debug { "debug" } else { "info" })
        .compact()
        .init();

    // ── Child Process Reaping ──────────────────────────────────────────────────
    // Tokio handles all child process reaping via:
    //   • Linux ≥5.3: pidfd_open(2) - independent of SIGCHLD
    //   • Older/macOS: installs its own SIGCHLD handler via sigaction
    // Manual SIGCHLD = SIG_IGN creates race conditions with tokio::process::Command.
    // Let tokio handle it - no manual signal setup needed.

    // ── Config: JSON file first, then CLI overrides ───────────────────────────
    let mut cfg = match AppConfig::load(cli.config.as_deref()) {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::error!("{}", e);
            std::process::exit(1);
        }
    };
    apply_cli_overrides(&mut cfg, cli);

    // ── Validation ────────────────────────────────────────────────────────────
    #[cfg(windows)]
    if cfg.uid.is_some() || cfg.gid.is_some() || !cfg.unix_socket.is_empty() {
        // Refused rather than ignored: both are there to limit who can do what.
        tracing::error!("uid, gid and the Unix socket are not supported on Windows");
        std::process::exit(1);
    }
    if !Path::new(&cfg.shell).exists() {
        tracing::error!("Shell not found: {}", cfg.shell);
        std::process::exit(1);
    }
    if !cfg.cwd.is_empty() && !Path::new(&cfg.cwd).is_dir() {
        tracing::error!("Working directory not valid: {}", cfg.cwd);
        std::process::exit(1);
    }
    if !cfg.cwd.is_empty() {
        // The file API only takes absolute paths.
        if let Some(path) = std::path::absolute(&cfg.cwd).ok().and_then(|path| path.into_os_string().into_string().ok())
        {
            cfg.cwd = path;
        }
    }

    if cfg.ssl && (cfg.ssl_cert.is_empty() || cfg.ssl_key.is_empty()) {
        tracing::error!("--ssl requires both --ssl-cert and --ssl-key");
        std::process::exit(1);
    }
    if cfg.ssl && !cfg.unix_socket.is_empty() {
        tracing::warn!("--ssl is ignored when --interface (Unix socket) is set");
    }
    if !cfg.auth_header.is_empty() && !cfg.credential.is_empty() {
        tracing::warn!("Both auth_header and credential are set; auth_header takes precedence");
    }
    if !cfg.auth_header.is_empty() && cfg.unix_socket.is_empty() && !is_loopback_host(&cfg.host) {
        tracing::warn!(
            host = %cfg.host,
            "auth_header trusts any client that sets the header: bind to loopback or a Unix socket \
             only the proxy can reach, and make the proxy strip client copies of the header"
        );
    }
    if cfg.url_arg && !cfg.writable {
        // URL arguments are command execution, which read-only mode forbids.
        tracing::warn!("--url-arg is ignored without --writable");
        cfg.url_arg = false;
    }

    if let Some(bad) = cfg.frame_ancestors.iter().find(|o| !is_origin(o)) {
        tracing::error!("Invalid frame ancestor {bad:?}: use http(s)://host[:port] with a host name or IPv4 address");
        std::process::exit(1);
    }

    // ── Pre-compute Basic Auth expected header value ──────────────────────────
    // Build "Basic <base64(user:pass)>" once at startup so ws_handler can
    // authenticate with a single string comparison per upgrade — no per-request
    // allocations or decoding.
    let expected_auth: Option<String> =
        if cfg.credential.is_empty() { None } else { Some(format!("Basic {}", base64_encode(&cfg.credential))) };

    // ── Serialise /api/config response once ───────────────────────────────────
    // Leaked for a 'static reference valid for the server's lifetime, avoiding
    // per-request serialisation.
    let config_json: &'static str = Box::leak(
        serde_json::to_string(&ConfigResponse {
            theme: cfg.theme.clone(),
            writable: cfg.writable,
            url_arg: cfg.url_arg,
            cwd: if cfg.cwd.is_empty() {
                std::env::current_dir().map(|p| paths::to_wire(&p)).unwrap_or_else(|_| "/".to_string())
            } else {
                paths::to_wire(Path::new(&cfg.cwd))
            },
        })
        .unwrap()
        .into_boxed_str(),
    );

    // ── Cache custom index.html once, with a small size guard ────────────────
    let custom_index: Option<&'static [u8]> = if cfg.index_path.is_empty() {
        None
    } else {
        let meta = match std::fs::metadata(&cfg.index_path) {
            Ok(m) => m,
            Err(e) => {
                tracing::error!("Cannot read custom index metadata {}: {}", cfg.index_path, e);
                std::process::exit(1);
            }
        };
        if meta.len() > tools::MAX_CUSTOM_INDEX_SIZE {
            tracing::error!(
                "Custom index {} is too large ({} bytes, max {} MiB)",
                cfg.index_path,
                meta.len(),
                tools::MAX_CUSTOM_INDEX_SIZE / (1024 * 1024)
            );
            std::process::exit(1);
        }
        match std::fs::read(&cfg.index_path) {
            Ok(content) => Some(Box::leak(content.into_boxed_slice()) as &'static [u8]),
            Err(e) => {
                tracing::error!("Cannot read custom index {}: {}", cfg.index_path, e);
                std::process::exit(1);
            }
        }
    };

    // ── Shutdown channel ──────────────────────────────────────────────────────
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let cfg = Arc::new(cfg);

    let state = Arc::new(AppState {
        config: Arc::clone(&cfg),
        client_count: std::sync::atomic::AtomicU32::new(0),
        shutdown_tx,
        expected_auth,
        custom_index,
        mcp_transmitters: std::sync::RwLock::new(std::collections::HashMap::new()),
        watch_sessions: std::sync::RwLock::new(std::collections::HashMap::new()),
        lsp: std::sync::Mutex::new(lsp::LspManager::default()),
    });

    tokio::spawn(lsp::reap_idle_sessions(Arc::clone(&state)));

    // ── Router ────────────────────────────────────────────────────────────────
    let bp = cfg.base_path.clone();

    let app = Router::new()
        // UI & Documentation
        .route(&format!("{}/", bp), get(serve_index))
        .route(&format!("{}/openapi.json", bp), get(serve_openapi))
        .route(&format!("{}/static/{{*path}}", bp), get(serve_asset))
        // REST API namespace
        .route(&format!("{}/api/config", bp), get(move || async move { serve_config(config_json).await }))
        .route(&format!("{}/api/exec", bp), post(serve_exec))
        .nest(&format!("{}/api/tools", bp), rest::router())
        .nest(&format!("{}/api/files", bp), rest::files_router())
        .nest(&format!("{}/api/lsp", bp), lsp::router())
        // WebSocket (industry standard convention)
        .route(&format!("{}/ws", bp), get(ws::ws_handler))
        // MCP Protocol namespace
        .route(&format!("{}/mcp/sse", bp), get(mcp::mcp_sse_handler))
        .route(
            &format!("{}/mcp/message", bp),
            post(mcp::mcp_message_handler).layer(axum::extract::DefaultBodyLimit::max(tools::MAX_TOOL_REQUEST_BODY)),
        )
        .layer(axum::middleware::from_fn_with_state(Arc::clone(&state), host_guard))
        .with_state(state);

    // ── Serve ─────────────────────────────────────────────────────────────────
    // Three mutually exclusive paths:
    //   1. Unix domain socket  (--interface, Unix only, no TLS)
    //   2. TLS TCP             (--ssl, uses axum-server + rustls)
    //   3. Plain TCP           (default)
    //
    // For paths 2 and 3, the TCP listener is bound via std::net::TcpListener
    // *before* privilege drop so the process can bind privileged ports (<1024)
    // as root and then safely drop to a less-privileged UID.

    #[cfg(unix)]
    if !cfg.unix_socket.is_empty() {
        serve_unix(app, &cfg, shutdown_rx).await;
        return;
    }

    serve_tcp(app, &cfg, shutdown_rx).await;
}

/// Overlays explicitly passed CLI flags onto the loaded JSON config.
#[rustfmt::skip] // aligned table: one flag per row
fn apply_cli_overrides(cfg: &mut AppConfig, cli: Cli) {
    if let Some(p) = cli.port          { cfg.port          = p; }
    if let Some(h) = cli.host          { cfg.host          = h; }
    if let Some(s) = cli.unix_socket   { cfg.unix_socket   = s; }
    if let Some(s) = cli.shell         { cfg.shell         = s; }
    if !cli.command.is_empty()         { cfg.shell         = cli.command[0].clone(); }
    if let Some(c) = cli.cwd           { cfg.cwd           = c; }
    if let Some(t) = cli.terminal_type { cfg.terminal_type = t; }
    if cli.writable                    { cfg.writable      = true; }
    if cli.readonly                    { cfg.writable      = false; }
    if let Some(m) = cli.max_clients   { cfg.max_clients   = m; }
    if cli.once                        { cfg.once          = true; }
    if cli.exit_no_conn                { cfg.exit_no_conn  = true; }
    if cli.check_origin                { cfg.check_origin  = true; }
    if let Some(c) = cli.credential    { cfg.credential    = c; }
    if let Some(a) = cli.auth_header   { cfg.auth_header   = a; }
    if !cli.allowed_hosts.is_empty()   { cfg.allowed_hosts.extend(cli.allowed_hosts); }
    if !cli.frame_ancestors.is_empty() { cfg.frame_ancestors.extend(cli.frame_ancestors); }
    if cli.url_arg                     { cfg.url_arg       = true; }
    if let Some(b) = cli.base_path     { cfg.base_path     = b.trim_end_matches('/').to_string(); }
    if let Some(i) = cli.index         { cfg.index_path    = i; }
    if let Some(p) = cli.ping_interval { cfg.ping_interval = p; }
    if let Some(u) = cli.uid           { cfg.uid           = Some(u); }
    if let Some(g) = cli.gid           { cfg.gid           = Some(g); }
    if cli.ssl                         { cfg.ssl           = true; }
    if let Some(c) = cli.ssl_cert      { cfg.ssl_cert      = c; }
    if let Some(k) = cli.ssl_key       { cfg.ssl_key       = k; }
}

// ── Unix domain socket server ─────────────────────────────────────────────────

#[cfg(unix)]
async fn serve_unix(app: Router, cfg: &AppConfig, shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    use tokio::net::UnixListener;

    let path = &cfg.unix_socket;

    // Remove a stale socket file from a previous run so bind doesn't fail.
    if Path::new(path).exists() {
        if let Err(e) = std::fs::remove_file(path) {
            tracing::error!("Cannot remove stale socket {}: {}", path, e);
            std::process::exit(1);
        }
    }

    let listener = match UnixListener::bind(path) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("Cannot bind Unix socket {}: {}", path, e);
            std::process::exit(1);
        }
    };

    tracing::info!("hterm v{} listening on unix:{}{}", VERSION, path, cfg.base_path);
    tracing::info!("Shell: {}  |  Terminal: {}  |  Writable: {}", cfg.shell, cfg.terminal_type, cfg.writable);

    axum::serve(listener, app).with_graceful_shutdown(make_shutdown_signal(shutdown_rx)).await.unwrap();

    tracing::info!("Server stopped");
}

// ── TCP server (plain or TLS) ─────────────────────────────────────────────────

async fn serve_tcp(app: Router, cfg: &AppConfig, shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    // ── Build SocketAddr supporting both IPv4 and IPv6 ────────────────────────
    // IPv6 addresses must be wrapped in brackets for SocketAddr parsing:
    //   "::1"  →  "[::1]:7681"
    //   "0.0.0.0" →  "0.0.0.0:7681"
    let addr_str = if cfg.host.contains(':') {
        format!("[{}]:{}", cfg.host, cfg.port)
    } else {
        format!("{}:{}", cfg.host, cfg.port)
    };

    let addr: std::net::SocketAddr = match addr_str.parse() {
        Ok(a) => a,
        Err(e) => {
            tracing::error!("Invalid bind address '{}': {}", addr_str, e);
            std::process::exit(1);
        }
    };

    // ── Bind the TCP socket first (may require root for port < 1024) ──────────
    let std_listener = match std::net::TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("Cannot bind {}: {}", addr, e);
            std::process::exit(1);
        }
    };
    std_listener.set_nonblocking(true).unwrap();
    limit_unsent(&std_listener);

    // ── Load TLS cert/key while we still have file-system access ─────────────
    // (must happen before privilege drop in case certs are root-readable only)
    let tls_config = if cfg.ssl {
        match axum_server::tls_rustls::RustlsConfig::from_pem_file(&cfg.ssl_cert, &cfg.ssl_key).await {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::error!("Failed to load TLS certificate/key: {}", e);
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    let scheme = if cfg.ssl { "https" } else { "http" };
    tracing::info!("hterm v{} listening on {}://{}{}", VERSION, scheme, addr, cfg.base_path);
    tracing::info!("Shell: {}  |  Terminal: {}  |  Writable: {}", cfg.shell, cfg.terminal_type, cfg.writable);

    // ── axum-server Handle for graceful shutdown ──────────────────────────────
    let handle = Handle::new();
    let handle_for_shutdown = handle.clone();

    tokio::spawn(async move {
        make_shutdown_signal(shutdown_rx).await;
        // Allow up to 10 seconds for in-flight WebSocket sessions to drain.
        handle_for_shutdown.graceful_shutdown(Some(Duration::from_secs(10)));
    });

    // ── Serve plain or TLS from the pre-bound std listener ───────────────────
    // TCP_NODELAY: keystroke echoes are tiny frames. With Nagle enabled each
    // one waits for the client's delayed ACK (~40 ms+), so typing over any
    // non-loopback link (or a tunnel) arrives in bursts. axum-server leaves
    // Nagle on unless the acceptor disables it.
    if let Some(tls) = tls_config {
        axum_server::from_tcp_rustls(std_listener, tls)
            .unwrap()
            .map(|tls| tls.acceptor(NoDelayAcceptor::new()))
            .handle(handle)
            .serve(app.into_make_service())
            .await
            .unwrap();
    } else {
        axum_server::from_tcp(std_listener)
            .unwrap()
            .acceptor(NoDelayAcceptor::new())
            .handle(handle)
            .serve(app.into_make_service())
            .await
            .unwrap();
    }

    tracing::info!("Server stopped");
}

/// Unsent bytes a connection may queue in the kernel. Without a limit the
/// send buffer autotunes to megabytes on a fast-but-far link, and that queue
/// sits ahead of keystroke echoes and Ctrl+C no matter how small hterm's own
/// outbound queue is (`WS_OUT_CAP`). Past this the socket stops taking writes,
/// so a slow client backpressures the shell instead. 32 KiB keeps two output
/// frames ready for when ACKs arrive, enough to keep the link full.
#[cfg(any(target_os = "linux", target_os = "android"))]
const TCP_UNSENT_LIMIT: i32 = 32 * 1024;

/// Sets `TCP_NOTSENT_LOWAT` on the listener; Linux copies it to every accepted
/// connection. Elsewhere this is a no-op. Behind a reverse proxy the queue
/// that matters is the proxy's, so this only helps direct connections.
fn limit_unsent(listener: &std::net::TcpListener) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use nix::libc;
        use std::os::fd::AsRawFd;
        let ret = unsafe {
            libc::setsockopt(
                listener.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_NOTSENT_LOWAT,
                &TCP_UNSENT_LIMIT as *const i32 as *const libc::c_void,
                std::mem::size_of::<i32>() as libc::socklen_t,
            )
        };
        if ret != 0 {
            tracing::warn!("TCP_NOTSENT_LOWAT not set: {}", std::io::Error::last_os_error());
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = listener;
}

// ── Route handlers ────────────────────────────────────────────────────────────

async fn serve_index(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !tools::check_auth(&state, &headers) {
        return tools::unauthorized(&state.config);
    }
    if let Some(content) = state.custom_index {
        // A user-supplied index may rely on inline scripts, so it only gets the
        // anti-framing directive.
        ([(axum::http::header::CONTENT_SECURITY_POLICY, frame_policy(&state.config))], axum::response::Html(content))
            .into_response()
    } else {
        if let Some(content) = Assets::get("index.html") {
            let policy = format!("{INDEX_CSP}; {}", frame_policy(&state.config));
            return ([(axum::http::header::CONTENT_SECURITY_POLICY, policy)], axum::response::Html(content.data))
                .into_response();
        }
        StatusCode::NOT_FOUND.into_response()
    }
}

/// Defense in depth behind the markdown sanitizer: previewed files are
/// untrusted and render same-origin, so only bundled scripts may run.
/// `wasm-unsafe-eval` is required by ghostty-web's WebAssembly core; styles stay
/// unrestricted because CodeMirror and mermaid inject them at runtime.
const INDEX_CSP: &str = "script-src 'self' 'wasm-unsafe-eval'; object-src 'none'; base-uri 'self'";

/// Stops other sites framing the terminal (clickjacking), except the origins
/// the operator listed.
fn frame_policy(cfg: &AppConfig) -> String {
    std::iter::once("frame-ancestors 'self'")
        .chain(cfg.frame_ancestors.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A plain `http(s)://host[:port]`. Wildcards, paths and anything that could
/// add another directive to the policy are refused, and so are IPv6 addresses:
/// CSP has no syntax for them, so browsers would silently ignore the entry.
fn is_origin(value: &str) -> bool {
    let Some(authority) = value.strip_prefix("http://").or_else(|| value.strip_prefix("https://")) else {
        return false;
    };
    let (host, port) = authority.split_once(':').unwrap_or((authority, "80"));
    !host.is_empty()
        && host.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c))
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

async fn serve_asset(axum::extract::Path(path): axum::extract::Path<String>) -> axum::response::Response {
    // The UI build keeps only a .gz of every file worth compressing; all browsers accept it.
    let gzipped = Assets::get(&format!("{path}.gz"));
    let encoding = gzipped.is_some().then_some([(axum::http::header::CONTENT_ENCODING, "gzip")]);
    match gzipped.or_else(|| Assets::get(&path)) {
        Some(content) => {
            let mime = mime_guess::from_path(&path).first_or_octet_stream();
            // Vite content-hashes every file under assets/, so a new build gets
            // new URLs and these can be cached forever. Unhashed files (sw.js,
            // manifest) must revalidate.
            let cache = if path.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
            (
                [(axum::http::header::CONTENT_TYPE, mime.as_ref()), (axum::http::header::CACHE_CONTROL, cache)],
                encoding,
                content.data,
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_config(json: &'static str) -> impl IntoResponse {
    ([(axum::http::header::CONTENT_TYPE, "application/json")], json)
}

async fn serve_openapi() -> impl IntoResponse {
    static OPENAPI_JSON: std::sync::LazyLock<Option<&'static str>> = std::sync::LazyLock::new(|| {
        // Source of truth is the tracked repo-root openapi.yaml, compiled in
        // directly so the served spec can never drift from the checked-in file.
        let yaml_str = include_str!("../openapi.yaml");
        let json_value: serde_json::Value = serde_yaml::from_str(yaml_str).ok()?;
        let json_str = serde_json::to_string_pretty(&json_value).ok()?;
        Some(Box::leak(json_str.into_boxed_str()))
    });

    match *OPENAPI_JSON {
        Some(json_str) => {
            (StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "application/json")], json_str).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Deserialize)]
struct ExecPayload {
    cmd: String,
}

#[derive(Serialize)]
struct ExecResponse {
    stdout: String,
    stderr: String,
    status: Option<i32>,
}

/// `shell` running one command.
#[cfg(not(windows))]
fn shell_command(shell: &str, cmd: &str) -> Command {
    let mut command = Command::new(shell);
    command.arg("-c").arg(cmd);
    command
}

/// `shell` running one command, with UTF-8 output: PowerShell and cmd write to
/// pipes in the console's code page otherwise. It gets a console of its own, so
/// that this doesn't change the one hterm runs in.
#[cfg(windows)]
fn shell_command(shell: &str, cmd: &str) -> Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let name = Path::new(shell).file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut command = Command::new(shell);
    command.creation_flags(CREATE_NO_WINDOW);
    match name.as_str() {
        // cmd has no -c, and takes the rest of the line as it is.
        "cmd" => command.raw_arg(format!("/d /s /c \"chcp 65001 >nul & {cmd}\"")),
        "powershell" | "pwsh" => {
            command.arg("-c").arg(format!("[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); {cmd}"))
        }
        _ => command.arg("-c").arg(cmd),
    };
    command
}

async fn serve_exec(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<ExecPayload>,
) -> impl IntoResponse {
    let cfg = &state.config;

    // Use unified auth check
    if !tools::check_auth(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !cfg.writable {
        return (StatusCode::FORBIDDEN, "Command execution is disabled (hterm is running in read-only mode).")
            .into_response();
    }

    let mut command = shell_command(&cfg.shell, &payload.cmd);
    tools::run_as_configured_user(&mut command, cfg);

    // Set cwd
    if !cfg.cwd.is_empty() {
        command.current_dir(&cfg.cwd);
    }

    // Hard timeout so a hung command can't hold the HTTP connection forever.
    const EXEC_TIMEOUT_SECS: u64 = 300;

    match tools::run_command_captured(command, EXEC_TIMEOUT_SECS).await {
        Ok(capture) if capture.timed_out => {
            let res = ExecResponse {
                stdout: String::new(),
                stderr: format!("Command timed out after {}s", EXEC_TIMEOUT_SECS),
                status: None,
            };
            (StatusCode::OK, Json(res)).into_response()
        }
        Ok(mut capture) => {
            if capture.stdout.truncated {
                capture.stdout.text.push_str("\n... (stdout truncated; combined output limit reached)");
            }
            if capture.stderr.truncated {
                capture.stderr.text.push_str("\n... (stderr truncated; combined output limit reached)");
            }
            let res = ExecResponse {
                stdout: capture.stdout.text,
                stderr: capture.stderr.text,
                status: capture.status.and_then(|s| s.code()),
            };
            (StatusCode::OK, Json(res)).into_response()
        }
        Err(e) => {
            let res = ExecResponse { stdout: String::new(), stderr: e, status: None };
            (StatusCode::INTERNAL_SERVER_ERROR, Json(res)).into_response()
        }
    }
}

/// Refuses requests whose Host fails [`tools::host_allowed`] (DNS rebinding).
async fn host_guard(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let host = tools::request_host(req.headers(), req.uri());
    if tools::host_allowed(&state.config, host) {
        return next.run(req).await;
    }
    let host = host.unwrap_or_default();
    tracing::warn!(host, "request refused: unknown Host (possible DNS rebinding)");
    let msg = if state.config.auth_header.is_empty() {
        format!("Host '{host}' is not allowed without auth. Add its name with --allowed-host, or enable auth.")
    } else {
        format!("Host '{host}' is not allowed. Add the name the proxy forwards with --allowed-host.")
    };
    (StatusCode::FORBIDDEN, msg).into_response()
}

/// Whether a bind address only accepts connections from this machine.
fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

// ── Utilities ─────────────────────────────────────────────────────────────────

/// Future that resolves when either Ctrl+C is received or the internal
/// shutdown channel fires.  Used for both `axum::serve` and `axum-server`
/// graceful-shutdown paths.
async fn make_shutdown_signal(mut rx: tokio::sync::watch::Receiver<bool>) {
    tokio::select! {
        _ = signal::ctrl_c() => {
            tracing::info!("Received Ctrl+C, shutting down…");
        }
        _ = async {
            loop {
                rx.changed().await.ok();
                if *rx.borrow() { break; }
            }
        } => {}
    }
}

/// Standard Base64 encoder (RFC 4648 §4).
///
/// Called once at startup to build the expected `Authorization` header value
/// from the configured `credential`, so `ws_handler` can authenticate with a
/// single `==` comparison.
fn base64_encode(input: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let bytes = input.as_bytes();
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);

    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_listed_origins_may_frame_the_terminal() {
        let mut cfg = super::AppConfig::default();
        assert_eq!(super::frame_policy(&cfg), "frame-ancestors 'self'");
        cfg.frame_ancestors = vec!["http://a.localhost:8787".into(), "https://b.example".into()];
        assert_eq!(super::frame_policy(&cfg), "frame-ancestors 'self' http://a.localhost:8787 https://b.example");

        assert!(cfg.frame_ancestors.iter().all(|o| super::is_origin(o)));
        for bad in [
            "",
            "*",
            "http://",
            "http://*",
            "https:",
            "a.example",
            "http://a/b",
            "http://a; script-src *",
            "http://a b",
            "http://:80",
            "http://a:",
            "http://a:+80",
            "http://[::1]:80",
        ] {
            assert!(!super::is_origin(bad), "{bad}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn accepted_connections_inherit_the_unsent_limit() {
        use nix::libc;
        use std::os::fd::AsRawFd;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        super::limit_unsent(&listener);
        let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (conn, _) = listener.accept().unwrap();
        let (mut value, mut len) = (0i32, std::mem::size_of::<i32>() as libc::socklen_t);
        let ret = unsafe {
            libc::getsockopt(
                conn.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_NOTSENT_LOWAT,
                &mut value as *mut i32 as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!((ret, value), (0, super::TCP_UNSENT_LIMIT));
    }
}
