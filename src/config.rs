use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;

/// Read when `--config` isn't given; it doesn't have to exist.
const DEFAULT_CONFIG_PATH: &str = "config.json";

/// Terminal font settings exposed to the browser.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_size: Option<u16>,
}

/// Full application configuration loaded from `config.json`.
///
/// All fields carry serde defaults so partial JSON files work; missing keys
/// fall back to the same values as [`AppConfig::default`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    // ── Network ───────────────────────────────────────────────────────────────
    /// TCP port to listen on (default: 7681, 0 = random).
    #[serde(default = "default_port")]
    pub port: u16,

    /// Host/interface to bind. Accepts IPv4 (`127.0.0.1`), IPv6 (`::1` / `::`),
    /// or a hostname. When `unix_socket` is non-empty this field is ignored.
    #[serde(default = "default_host")]
    pub host: String,

    /// Bind to a Unix domain socket path instead of a TCP port.
    /// When set, `host`, `port`, and `ssl` are all ignored.
    /// Unix sockets are not available on Windows.
    #[serde(default)]
    pub unix_socket: String,

    // ── Shell ─────────────────────────────────────────────────────────────────
    /// Shell executable (default: `$SHELL` or `/bin/bash`).
    #[serde(default = "default_shell")]
    pub shell: String,

    /// Working directory for the spawned shell. Empty means inherit.
    #[serde(default)]
    pub cwd: String,

    /// `TERM` environment variable reported to the shell.
    #[serde(default = "default_terminal_type")]
    pub terminal_type: String,

    // ── Access control ────────────────────────────────────────────────────────
    /// Allow terminal input, file writes and command execution (read-only by default for
    /// safety, matching ttyd's `-W` / `--writable` convention).
    #[serde(default)]
    pub writable: bool,

    /// Maximum concurrent clients (0 = unlimited).
    #[serde(default)]
    pub max_clients: u32,

    /// Exit after the first client disconnects.
    #[serde(default)]
    pub once: bool,

    /// Exit when the last client disconnects.
    #[serde(default)]
    pub exit_no_conn: bool,

    /// Also reject WebSocket upgrades that carry no `Origin` header (non-browser
    /// clients). Upgrades whose `Origin` doesn't match `Host` or an
    /// `allowed_hosts` name are always rejected (see `ws::origin_allowed`).
    #[serde(default)]
    pub check_origin: bool,

    /// HTTP Basic Auth credential in `username:password` format.
    /// Empty disables Basic Auth.
    #[serde(default)]
    pub credential: String,

    /// HTTP header name for reverse-proxy authentication (e.g. `X-Remote-User`).
    ///
    /// When non-empty, the server trusts this header (set by the upstream proxy)
    /// to mean the request is authenticated, and skips Basic Auth entirely.
    /// The header *value* is treated as the username and logged, but not
    /// validated; a blank value is refused. Any client that reaches the port can
    /// send the header, so only use this behind a trusted proxy that strips
    /// client copies of it. The Host guard stays on in this mode.
    #[serde(default)]
    pub auth_header: String,

    /// Extra `Host` names accepted without Basic auth (and WebSocket `Origin`
    /// names). Loopback names and IP literals are always accepted; any other
    /// name is refused to block DNS rebinding (see `tools::host_allowed`).
    #[serde(default)]
    pub allowed_hosts: Vec<String>,

    /// Origins (`http://host:port`) whose pages may show the terminal in a frame,
    /// besides hterm's own. Empty keeps every other site out (clickjacking).
    #[serde(default)]
    pub frame_ancestors: Vec<String>,

    // ── Reverse-proxy / routing ───────────────────────────────────────────────
    /// URL prefix for reverse-proxy deployments (e.g. `/terminal`).
    #[serde(default)]
    pub base_path: String,

    /// Serve a custom `index.html` from this path instead of the embedded one.
    #[serde(default)]
    pub index_path: String,

    // ── Behaviour ─────────────────────────────────────────────────────────────
    /// Allow clients to append extra shell arguments via the WebSocket URL's
    /// query string (e.g. `ws://host/ws?arg=-c&arg=ls`).
    ///
    /// When enabled, repeated `arg=<value>` pairs are decoded and appended to
    /// the shell's argv before `execve`.  Disabled by default because it lets
    /// any connected client run arbitrary commands; ignored without `writable`.
    #[serde(default)]
    pub url_arg: bool,

    /// WebSocket keepalive ping interval in seconds (0 = no pings).
    #[serde(default = "default_ping_interval")]
    pub ping_interval: u64,

    // ── Privilege drop ────────────────────────────────────────────────────────
    /// Drop to this numeric user ID **in each spawned shell child**.
    /// The server process itself keeps its original UID so it can accept
    /// new connections and bind to the configured port.
    #[serde(default)]
    pub uid: Option<u32>,

    /// Drop to this numeric group ID **in each spawned shell child**.
    /// Applied before `uid` drop in the child.
    #[serde(default)]
    pub gid: Option<u32>,

    // ── TLS ───────────────────────────────────────────────────────────────────
    /// Enable TLS.  Requires `ssl_cert` and `ssl_key`.
    #[serde(default)]
    pub ssl: bool,

    #[serde(default)]
    pub ssl_cert: String,

    #[serde(default)]
    pub ssl_key: String,

    #[serde(default)]
    pub theme: ThemeConfig,
}

#[rustfmt::skip]
fn default_port()          -> u16    { 7681 }
#[rustfmt::skip]
fn default_host()          -> String { "127.0.0.1".into() }
#[rustfmt::skip]
#[cfg(not(windows))]
fn default_shell()         -> String { std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into()) }
/// Windows PowerShell, which every Windows has, or else cmd. `SHELL` is not
/// used: Git Bash sets it to a path that only works inside Git Bash.
#[cfg(windows)]
fn default_shell() -> String {
    let powershell = std::env::var("SystemRoot")
        .map(|root| format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe"))
        .ok()
        .filter(|path| std::path::Path::new(path).exists());
    powershell.or_else(|| std::env::var("COMSPEC").ok()).unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".into())
}
#[rustfmt::skip]
fn default_terminal_type() -> String { "xterm-256color".into() }
#[rustfmt::skip]
fn default_ping_interval() -> u64    { 5 }

#[rustfmt::skip] // aligned defaults table
impl Default for AppConfig {
    fn default() -> Self {
        Self {
            port:          default_port(),
            host:          default_host(),
            unix_socket:   String::new(),
            shell:         default_shell(),
            cwd:           String::new(),
            terminal_type: default_terminal_type(),
            writable:      false,
            max_clients:   0,
            once:          false,
            exit_no_conn:  false,
            check_origin:  false,
            credential:    String::new(),
            auth_header:   String::new(),
            allowed_hosts: Vec::new(),
            frame_ancestors: Vec::new(),
            base_path:     String::new(),
            index_path:    String::new(),
            url_arg:       false,
            ping_interval: default_ping_interval(),
            uid:           None,
            gid:           None,
            ssl:           false,
            ssl_cert:      String::new(),
            ssl_key:       String::new(),
            theme:         ThemeConfig::default(),
        }
    }
}

impl AppConfig {
    /// Load from `path`, or from [`DEFAULT_CONFIG_PATH`] if it exists. Missing
    /// fields take their [`Default`] value.
    ///
    /// A file that can't be used is an error, never the defaults: those have no
    /// credential, so carrying on would serve the terminal without a login.
    pub fn load(path: Option<&str>) -> Result<Self, String> {
        let file = path.unwrap_or(DEFAULT_CONFIG_PATH);
        let data = match fs::read_to_string(file) {
            Ok(data) => data,
            Err(e) if path.is_none() && e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("Cannot read config {file}: {e}")),
        };
        serde_json::from_str(&data).map_err(|e| format!("Cannot parse config {file}: {e}"))
    }
}

/// Response body for `GET /api/config`.
///
/// Only the fields the browser needs are included.
/// Secrets (credentials, key file paths) are never sent to the client.
#[derive(Serialize)]
#[rustfmt::skip]
pub struct ConfigResponse {
    pub theme:    ThemeConfig,
    pub writable: bool,
    pub url_arg:  bool,
    pub cwd:      String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unusable_config_is_an_error_not_the_defaults() {
        let file = std::env::temp_dir().join(format!("hterm-config-{}.json", uuid::Uuid::new_v4()));
        let path = file.to_str().unwrap();
        assert!(
            AppConfig::load(Some(path)).unwrap_err().contains("Cannot read"),
            "a path that was asked for must exist"
        );

        fs::write(&file, r#"{ "credential": "u:p", }"#).unwrap();
        assert!(AppConfig::load(Some(path)).unwrap_err().contains("Cannot parse"));

        fs::write(&file, r#"{ "credential": "u:p" }"#).unwrap();
        let cfg = AppConfig::load(Some(path)).unwrap();
        assert_eq!((cfg.credential.as_str(), cfg.port), ("u:p", default_port()));
        fs::remove_file(file).unwrap();
    }
}
