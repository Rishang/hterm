use axum::extract::ws::{Message, WebSocket};
use axum::extract::{RawQuery, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use bytes::{Buf, Bytes, BytesMut};
use futures::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time;

use crate::config::AppConfig;
use crate::pty::PtySession;

// ── Binary protocol constants (must match TermTab.svelte) ─────────────────────
const MSG_INPUT: u8 = 0; // client → server: keystroke data
const MSG_OUTPUT: u8 = 1; // server → client: PTY output
const MSG_RESIZE: u8 = 2; // client → server: terminal resize (cols u16 BE, rows u16 BE)
                          // 3 is reserved for the error frame the browser renders inline.
const MSG_CWD: u8 = 4; // server → client: shell working directory (UTF-8 path)
const MSG_ECHO_ACK: u8 = 5; // server → client: input frames answered (u32 BE), input hidden (u8)
const MSG_OUTPUT_ACK: u8 = 10; // client → server: output bytes drawn so far (u32 BE, wrapping); 6 to 9 are taken

// ── Tuning ────────────────────────────────────────────────────────────────────

/// PTY read buffer.  8 KiB halves syscall count vs. 4 KiB on heavy output
/// while staying well inside one 16 KiB coalesce window.
const PTY_BUF_SIZE: usize = 8 * 1024;

/// Maximum time to accumulate PTY output before flushing a WebSocket frame.
const COALESCE_WINDOW: Duration = Duration::from_millis(1);

/// Flush immediately once coalesced data reaches this size.
const MAX_COALESCE_SIZE: usize = 16 * 1024;

/// Outbound message channel depth (writer task).  Kept small so a slow link
/// backpressures the PTY (and the shell) instead of queueing seconds of output
/// ahead of keystroke echoes: worst case 4 × 16 KiB = 64 KiB per session.
const WS_OUT_CAP: usize = 4;

/// How long the shell gets to answer a keystroke before the browser is told
/// it was answered (mosh uses the same 50 ms). Output it produced in that time
/// is sent ahead of the acknowledgement, so the browser's local echo knows the
/// screen is up to date.
const ECHO_WAIT: Duration = Duration::from_millis(50);

/// Output the browser may have outstanding: sent, but not yet acknowledged as
/// drawn. Behind a tunnel or reverse proxy the socket hterm writes to is a
/// fast local one, so the proxy swallows megabytes and a keystroke's echo or
/// Ctrl+C waits for all of it to cross the slow part. Counting what reached the
/// screen is the only backpressure that spans the whole path. 128 KiB delays an
/// echo by about 0.1 s at 10 Mbit/s and still allows over 1 MB/s at 100 ms.
const OUTPUT_WINDOW: u32 = 128 * 1024;

/// Inbound command channel depth. Keep this large enough that short paste/input
/// bursts do not block the WebSocket reader while PTY output is busy.
const PTY_CMD_CAP: usize = 64;

/// While input waits on a shell that isn't reading, the echo acknowledgement
/// is repeated this often. It acknowledges nothing new, but tells the browser
/// the link is alive: its stall check fires after 2 s without any frame.
const BUSY_ACK_INTERVAL: Duration = Duration::from_secs(1);

// ─────────────────────────────────────────────────────────────────────────────

/// Shared application state held in an `Arc` by every connection handler.
pub struct AppState {
    pub config: Arc<AppConfig>,

    /// Number of currently connected clients.
    pub client_count: std::sync::atomic::AtomicU32,

    /// Send `true` to trigger a graceful server shutdown.
    pub shutdown_tx: tokio::sync::watch::Sender<bool>,

    /// Pre-built `"Basic <base64(user:pass)>"` string for O(1) Basic Auth
    /// comparison on each WebSocket upgrade.  `None` when auth is disabled.
    pub expected_auth: Option<String>,

    /// Optional custom index.html loaded once at startup.
    pub custom_index: Option<&'static [u8]>,

    /// Active MCP SSE channels.
    ///
    /// Uses a `std::sync::RwLock` because the lock is never held across `.await`
    /// points — only quick insert/remove/lookup operations.  This avoids the
    /// overhead of tokio's async lock machinery.
    pub mcp_transmitters:
        std::sync::RwLock<std::collections::HashMap<String, tokio::sync::mpsc::Sender<axum::response::sse::Event>>>,

    /// Active file-explorer watch sessions, mapping session id to the channel
    /// that updates which directories that session watches. Removing an entry
    /// closes the channel, which stops the watcher task and releases its inotify
    /// watches. Same `std::sync::RwLock` rationale as `mcp_transmitters`.
    pub watch_sessions: std::sync::RwLock<std::collections::HashMap<String, tokio::sync::mpsc::Sender<Vec<String>>>>,

    /// Persistent language-server sessions used by the file editor. The lock is
    /// only held for synchronous pool bookkeeping, never across process I/O.
    pub lsp: std::sync::Mutex<crate::lsp::LspManager>,
}

/// What the browser's local echo is told about input (`MSG_ECHO_ACK`): how
/// many input frames the shell has had `ECHO_WAIT` to answer, and whether the
/// program reading the terminal hides input (a password prompt).
#[derive(Default)]
struct EchoAck {
    /// Input frames written to the PTY.
    received: u32,
    received_at: Option<time::Instant>,
    /// The next acknowledgement: when it is due, and the frame count it covers.
    due: Option<(time::Instant, u32)>,
    acked: u32,
    hidden: bool,
}

impl EchoAck {
    fn on_input(&mut self) {
        let now = time::Instant::now();
        self.received = self.received.wrapping_add(1);
        self.received_at = Some(now);
        self.due.get_or_insert((now + ECHO_WAIT, self.received));
    }

    fn due_at(&self) -> Option<time::Instant> {
        self.due.map(|(at, _)| at)
    }

    /// Acknowledge the input that is due, and schedule the input received since.
    fn ack_due(&mut self) {
        if let Some((_, seq)) = self.due.take() {
            self.acked = seq;
        }
        if let (true, Some(at)) = (self.received != self.acked, self.received_at) {
            self.due = Some((at + ECHO_WAIT, self.received));
        }
    }

    fn frame(&mut self, hidden: bool) -> Message {
        self.hidden = hidden;
        let mut frame = BytesMut::with_capacity(6);
        frame.extend_from_slice(&[MSG_ECHO_ACK]);
        frame.extend_from_slice(&self.acked.to_be_bytes());
        frame.extend_from_slice(&[hidden as u8]);
        Message::Binary(frame.freeze())
    }
}

/// Input from the browser on its way to the shell, owned by the PTY task.
///
/// Frames are queued and written as the shell reads them, never awaited whole:
/// a program that echoes input (`cat`) stops reading while its output backs
/// up, so a blocking write that stops PTY reads hangs the session on a paste.
/// Frames are always taken, so a Ctrl+C typed behind a stuck paste is seen;
/// the queue is not capped because whoever can type here can already run
/// anything in the shell (read-only clients' input never gets this far).
struct Input {
    /// Input frames, each a zero-copy slice of its WebSocket message.
    cmd_rx: mpsc::Receiver<Bytes>,
    /// The latest terminal size (cols, rows). A watch channel keeps only the
    /// newest value, so a resize is never dropped while input is backed up.
    resize_rx: watch::Receiver<(u16, u16)>,
    /// Frames not yet fully written, oldest first.
    frames: VecDeque<Bytes>,
    echo: EchoAck,
    /// Output bytes the browser says it has drawn; `None` until a client first
    /// reports it, and one that never does isn't limited.
    drawn_rx: watch::Receiver<Option<u32>>,
    /// Output bytes sent, wrapping like the browser's count.
    sent: u32,
}

impl Input {
    fn new(
        cmd_rx: mpsc::Receiver<Bytes>,
        resize_rx: watch::Receiver<(u16, u16)>,
        drawn_rx: watch::Receiver<Option<u32>>,
    ) -> Self {
        Self { cmd_rx, resize_rx, frames: VecDeque::new(), echo: EchoAck::default(), drawn_rx, sent: 0 }
    }

    /// Whether the browser keeps up, so more output may be read from the shell.
    fn window_open(&self) -> bool {
        self.drawn_rx.borrow().is_none_or(|drawn| self.sent.wrapping_sub(drawn) < OUTPUT_WINDOW)
    }

    /// Wait for the next input event and handle it: queue a frame, write
    /// queued input as the shell takes it, or apply a resize. Cancel safe, so
    /// it can race PTY reads. Returns `false` once the session should stop.
    async fn serve(&mut self, session: &PtySession) -> bool {
        tokio::select! {
            biased;
            frame = self.cmd_rx.recv() => match frame {
                Some(frame) => {
                    self.queue(frame);
                    true
                }
                None => false, // ws_reader exited
            },
            res = session.write_some(self.frames.front().map_or(&[][..], |f| &f[..])), if !self.frames.is_empty() => {
                match res {
                    Ok(n) => {
                        let front = self.frames.front_mut().expect("guarded by !is_empty");
                        front.advance(n);
                        if front.is_empty() {
                            self.frames.pop_front();
                            self.echo.on_input(); // counted once the shell has all of it
                        }
                        true
                    }
                    Err(e) => {
                        tracing::error!("PTY write error: {}", e);
                        false
                    }
                }
            },
            Ok(()) = self.resize_rx.changed() => {
                let (cols, rows) = *self.resize_rx.borrow_and_update();
                if let Err(e) = session.resize(rows, cols) {
                    // Non-fatal: the terminal just won't reflow until the next resize.
                    tracing::warn!("PTY resize error: {}", e);
                }
                true
            },
            // The caller checks `window_open` again.
            Ok(()) = self.drawn_rx.changed() => true,
        }
    }

    fn queue(&mut self, frame: Bytes) {
        // A lone Ctrl+C drops input still queued here, as the terminal driver
        // flushes unread input when it interrupts: otherwise it would wait
        // behind the rest of a paste. Dropped frames still count as answered,
        // since the browser numbers every frame it sent.
        if frame[..] == [0x03] {
            for _ in self.frames.drain(..) {
                self.echo.on_input();
            }
        }
        self.frames.push_back(frame);
    }
}

// ── WebSocket upgrade handler ─────────────────────────────────────────────────

/// axum handler for `GET /ws`.
///
/// Performs authentication, rate-limiting, and origin checks before handing
/// the connection off to [`handle_socket`].
///
/// URL query parameters of the form `?arg=foo&arg=bar` are extracted here and
/// forwarded to the shell's argv when `url_arg` is enabled in config.
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    RawQuery(query): RawQuery,
    uri: axum::http::Uri,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let cfg = &state.config;

    // ── Authentication ────────────────────────────────────────────────────────
    // Shared with REST/MCP/LSP so the rule lives in one place. Plain 401: a
    // WebSocket client cannot answer a Basic challenge.
    if !crate::tools::check_auth(&state, &headers) {
        tracing::warn!("WebSocket upgrade rejected: not authenticated");
        return StatusCode::UNAUTHORIZED.into_response();
    }

    // ── Origin check ──────────────────────────────────────────────────────────
    // Always on: browsers apply no CORS to WebSockets, so this is the only thing
    // stopping any website from opening a shell here with the user's cached
    // credentials. Runs before a client slot is taken so rejects cannot leak it.
    let origin = headers.get(axum::http::header::ORIGIN).and_then(|v| v.to_str().ok());
    let host = crate::tools::request_host(&headers, &uri);
    if !origin_allowed(cfg, origin, host) {
        tracing::warn!(origin, host, "WebSocket upgrade rejected: origin mismatch");
        return StatusCode::FORBIDDEN.into_response();
    }

    // ── Client-limit + once-mode guard ────────────────────────────────────────
    let Some(slot) = ClientSlot::acquire(&state) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };

    // ── URL arg passthrough ───────────────────────────────────────────────────
    // Decode repeated `?arg=<value>` pairs from the query string and pass them
    // as extra shell argv entries.  Only active when `url_arg = true`.
    //
    // Example: `ws://host/ws?arg=-c&arg=ls%20-la`
    //   → execve("/bin/bash", ["/bin/bash", "-c", "ls -la"], env)
    // Extra argv is command execution, so read-only mode never honours it
    // (startup also clears `url_arg` without `writable`; checked here too).
    let url_args: Vec<String> =
        if cfg.url_arg && cfg.writable { parse_url_args(query.as_deref().unwrap_or("")) } else { vec![] };

    // A failed handshake drops this callback, and with it the slot.
    ws.on_upgrade(move |socket| handle_socket(socket, state, slot, url_args)).into_response()
}

/// Whether a WebSocket upgrade may proceed. A browser always sends `Origin`,
/// so a present one must name this server: its authority equals `Host`, or its
/// host name is in `allowed_hosts` (e.g. `localhost` for the Vite dev server).
/// Browsers omit the scheme's default port from `Origin` while some proxies add
/// it to `Host` (`$host:$server_port`), so it is ignored on both sides.
/// Opaque origins (`null`) fail. A missing `Origin` means a non-browser client,
/// which cannot ride the user's credentials; `check_origin` rejects it too.
fn origin_allowed(cfg: &AppConfig, origin: Option<&str>, host: Option<&str>) -> bool {
    let Some(origin) = origin else { return !cfg.check_origin };
    let Some((scheme, authority)) = origin.split_once("://") else { return false };
    let default_port = if scheme.eq_ignore_ascii_case("https") { ":443" } else { ":80" };
    let authority_name = authority.strip_suffix(default_port).unwrap_or(authority);
    if host.is_some_and(|h| authority_name.eq_ignore_ascii_case(h.strip_suffix(default_port).unwrap_or(h))) {
        return true;
    }
    let name = match authority.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => name,
        _ => authority,
    };
    cfg.allowed_hosts.iter().any(|h| name.eq_ignore_ascii_case(h))
}

/// One reserved terminal slot in `client_count`. Released on drop, so every
/// exit path (failed handshake, PTY spawn error, session end) gives it back.
struct ClientSlot(Arc<AppState>);

impl ClientSlot {
    /// Atomically reserves a slot, or `None` when `max_clients` or `once` is
    /// already satisfied.
    fn acquire(state: &Arc<AppState>) -> Option<Self> {
        let cfg = &state.config;
        let previous = state.client_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let slot = Self(Arc::clone(state));
        if (cfg.max_clients > 0 && previous >= cfg.max_clients) || (cfg.once && previous > 0) {
            return None; // `slot` drops here and reverts the increment
        }
        Some(slot)
    }
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.client_count.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

// ── Session handler ───────────────────────────────────────────────────────────

/// Handle one WebSocket connection.
///
/// ### Task topology (3 tasks, no `Arc<PtySession>`)
///
/// ```text
/// ws_reader ──[Bytes, size]──► pty_main ──[Message]──► writer ──► ws_sink
/// lightweight              owns PTY               owns sink
///                          pings merged here
/// ```
///
/// `pty_main` owns the `PtySession` value directly — no `Arc` overhead.
/// Pings are merged into `pty_main` via `select!` to avoid a 4th task.
async fn handle_socket(socket: WebSocket, state: Arc<AppState>, slot: ClientSlot, url_args: Vec<String>) {
    let cfg = &state.config;
    let ping_interval = Duration::from_secs(cfg.ping_interval);
    let writable = cfg.writable;

    // `slot` already counts this client; just read the total for logging.
    let count = state.client_count.load(std::sync::atomic::Ordering::Relaxed);
    tracing::info!(
        shell    = %cfg.shell,
        url_args = ?url_args,
        clients  = count,
        "Terminal session started"
    );

    let session = match PtySession::spawn(&cfg.shell, &url_args, &cfg.cwd, &cfg.terminal_type, cfg.uid, cfg.gid) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("PTY spawn failed: {}", e);
            return; // dropping `slot` releases the count
        }
    };

    let (mut ws_sink, mut ws_stream) = socket.split();

    // Outbound channel: pty_main → writer → ws_sink
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(WS_OUT_CAP);
    // Inbound: input frames and the latest terminal size, ws_reader → pty_main
    let (cmd_tx, cmd_rx) = mpsc::channel::<Bytes>(PTY_CMD_CAP);
    let (resize_tx, resize_rx) = watch::channel((0u16, 0u16));
    let (drawn_tx, drawn_rx) = watch::channel(None);

    // ── Writer: owns ws_sink exclusively — zero lock contention ──────────────
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if ws_sink.send(msg).await.is_err() {
                break;
            }
        }
        // Send a clean WebSocket close frame after draining the outbound queue.
        let _ = ws_sink.close().await;
    });

    // ── PTY main: owns PtySession, coalesces output, handles cmds + pings ────
    let mut pty_main =
        tokio::spawn(pty_main_loop(session, Input::new(cmd_rx, resize_rx, drawn_rx), out_tx.clone(), ping_interval));

    // ── WS reader: minimal work — parse frames, forward input and sizes ──────
    let mut ws_reader = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_stream.next().await {
            match msg {
                Message::Binary(data) if !data.is_empty() => match data[0] {
                    MSG_INPUT if writable && data.len() > 1 => {
                        // `Bytes::slice` is zero-copy (refcount bump + offset adjust).
                        if cmd_tx.send(data.slice(1..)).await.is_err() {
                            break;
                        }
                    }
                    MSG_RESIZE if data.len() >= 5 => {
                        let cols = u16::from_be_bytes([data[1], data[2]]);
                        let rows = u16::from_be_bytes([data[3], data[4]]);
                        if cols > 0 && rows > 0 {
                            // Never blocks, and the newest size replaces any unapplied one.
                            resize_tx.send_replace((cols, rows));
                        }
                    }
                    MSG_OUTPUT_ACK if data.len() >= 5 => {
                        drawn_tx.send_replace(Some(u32::from_be_bytes([data[1], data[2], data[3], data[4]])));
                    }
                    _ => {}
                },
                Message::Close(_) => break,
                _ => {}
            }
            // Dropping cmd_tx when this task exits signals pty_main to stop.
        }
    });

    // ── Wait for whichever side finishes first ────────────────────────────────
    tokio::select! {
        _ = &mut pty_main  => ws_reader.abort(),  // shell exited
        _ = &mut ws_reader => pty_main.abort(),   // client disconnected
    }

    // Drop our clone of out_tx.  Once pty_main's clone also drops (task
    // completed or aborted above), the writer sees a closed channel, drains
    // any already-queued frames (including the shell's final output), then
    // exits naturally.  Previously writer.abort() was used here, which
    // discarded the last output frame on clean shell exit.
    drop(out_tx);
    let _ = writer.await;

    drop(slot);
    let remaining = state.client_count.load(std::sync::atomic::Ordering::SeqCst);
    tracing::info!(clients = remaining, "Terminal session ended");

    if cfg.once || (cfg.exit_no_conn && remaining == 0) {
        let reason = if cfg.once { "--once" } else { "--exit-no-conn" };
        tracing::info!("Initiating shutdown ({})", reason);
        let _ = state.shutdown_tx.send(true);
    }
}

// ── PTY main loop ─────────────────────────────────────────────────────────────

/// Owns `PtySession`. Reads PTY output with a 1 ms coalesce window (up to
/// 16 KiB per frame), feeds input and resizes to the shell, and sends
/// WebSocket keepalive pings — all in a single task.
async fn pty_main_loop(session: PtySession, mut input: Input, out_tx: mpsc::Sender<Message>, ping_interval: Duration) {
    let mut buf = [0u8; PTY_BUF_SIZE];
    // Pre-allocate the coalesce buffer with the MSG_OUTPUT type byte already
    // at index 0, so each flush is a single Binary frame with no header copy.
    let mut coalesce = BytesMut::with_capacity(MAX_COALESCE_SIZE + 1);
    coalesce.extend_from_slice(&[MSG_OUTPUT]);

    // A zero period panics.
    let mut ping_ticker = time::interval(ping_interval.max(Duration::from_secs(1)));
    // Default `Burst` would fire every tick missed during heavy output back to
    // back, filling the small outbound queue with pings instead of output.
    ping_ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    ping_ticker.tick().await; // discard the immediate first tick
    let mut busy_ticker = time::interval(BUSY_ACK_INTERVAL);
    busy_ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

    // Working-directory tracking for the explorer's auto-cd. Reported once up
    // front so a client that enables auto-cd before running anything still knows
    // where the shell started, then only when the path actually changes.
    let mut last_cwd = String::new();
    if let Some(msg) = cwd_frame(&session, &mut last_cwd) {
        if out_tx.send(msg).await.is_err() {
            return;
        }
    }

    'outer: loop {
        // Read before `input.serve` borrows `input` for the select.
        let ack_due = input.echo.due_at();
        let backed_up = !input.frames.is_empty();
        let window_open = input.window_open();
        tokio::select! {
            biased;

            // ── Client → PTY (keystrokes / resize) ───────────────────────────
            go = input.serve(&session) => if !go { break },

            // ── PTY → client (hot path) ───────────────────────────────────────
            res = session.read(&mut buf), if window_open => match res {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    coalesce.extend_from_slice(&buf[..n]);

                    // Accumulate further output within COALESCE_WINDOW before
                    // flushing, up to MAX_COALESCE_SIZE.  The sleep is pinned
                    // once per outer read, not re-created per inner iteration.
                    if coalesce.len() < MAX_COALESCE_SIZE {
                        let deadline = time::sleep(COALESCE_WINDOW);
                        tokio::pin!(deadline);

                        'inner: loop {
                            tokio::select! {
                                biased;
                                go = input.serve(&session) => if !go { break 'outer },
                                res = session.read(&mut buf) => match res {
                                    Ok(0) | Err(_) => {
                                        flush_coalesce(&mut coalesce, &out_tx, &session, &mut input).await;
                                        break 'outer;
                                    }
                                    Ok(n) => {
                                        coalesce.extend_from_slice(&buf[..n]);
                                        if coalesce.len() >= MAX_COALESCE_SIZE {
                                            break 'inner;
                                        }
                                    }
                                },
                                _ = &mut deadline => break 'inner,
                            }
                        }
                    }

                    if flush_coalesce(&mut coalesce, &out_tx, &session, &mut input).await { break; }

                    // A password prompt turns echo off as it is printed: tell
                    // local echo right behind the prompt, not at the next key.
                    let hidden = session.hides_input();
                    if hidden != input.echo.hidden {
                        let msg = input.echo.frame(hidden);
                        if send(msg, &out_tx, &session, &mut input).await { break; }
                    }

                    // A finished output burst is the cheapest signal that a
                    // command completed and the prompt was redrawn — the moment
                    // the shell's cwd can have changed.
                    if let Some(msg) = cwd_frame(&session, &mut last_cwd) {
                        if send(msg, &out_tx, &session, &mut input).await { break; }
                    }
                }
            },

            // ── Echo acknowledgement: after any output read above (biased), so
            // not while the window leaves output unread ──
            _ = time::sleep_until(ack_due.unwrap_or_else(time::Instant::now)), if window_open && ack_due.is_some() => {
                input.echo.ack_due();
                let msg = input.echo.frame(session.hides_input());
                if send(msg, &out_tx, &session, &mut input).await { break; }
            },

            // ── Input backed up: the browser still hears from the server ────
            _ = busy_ticker.tick(), if backed_up => {
                let msg = input.echo.frame(session.hides_input());
                if send(msg, &out_tx, &session, &mut input).await { break; }
            },

            // ── Keepalive ping (merged here — avoids a 4th task + ~64 KiB stack)
            // A full queue means frames are already flowing, so the connection
            // is alive; skip the ping rather than block keystrokes behind it.
            _ = ping_ticker.tick(), if !ping_interval.is_zero() => {
                if let Err(mpsc::error::TrySendError::Closed(_)) = out_tx.try_send(Message::Ping(Bytes::new())) {
                    break;
                }
            },
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Flush the coalesce buffer as a single `Binary` WebSocket frame.
///
/// Copies the accumulated data into a `Bytes` value and reuses the existing
/// `Vec` allocation for the next coalesce window, avoiding a fresh 16 KiB
/// allocation on every flush.
///
/// Returns `true` if the session should stop (see `send`).
async fn flush_coalesce(
    coalesce: &mut BytesMut,
    tx: &mpsc::Sender<Message>,
    session: &PtySession,
    input: &mut Input,
) -> bool {
    let payload = coalesce.split().freeze();
    input.sent = input.sent.wrapping_add(payload.len() as u32 - 1);
    coalesce.reserve(MAX_COALESCE_SIZE + 1);
    coalesce.extend_from_slice(&[MSG_OUTPUT]);
    send(Message::Binary(payload), tx, session, input).await
}

/// Queue a frame for the client. While the outbound queue is full (client
/// slower than the shell), input keeps being served so Ctrl+C reaches the
/// shell without waiting for the backlog to drain. Returns `true` if the
/// session should stop (client gone, or PTY write failed).
async fn send(msg: Message, tx: &mpsc::Sender<Message>, session: &PtySession, input: &mut Input) -> bool {
    loop {
        tokio::select! {
            biased;
            go = input.serve(session) => if !go { return true },
            permit = tx.reserve() => return match permit {
                Ok(permit) => { permit.send(msg); false }
                Err(_) => true,
            },
        }
    }
}

/// Build a `MSG_CWD` frame when the shell has moved to a different directory.
///
/// Called once per output flush — the point at which a command has finished and
/// the prompt has been redrawn. Returns `None` when the path is unchanged, so an
/// unchanging cwd never puts a frame on the wire, and an idle terminal (no
/// output, no flush) does no work at all.
fn cwd_frame(session: &PtySession, last: &mut String) -> Option<Message> {
    let cwd = session.cwd()?;
    cwd.to_str()?; // the browser couldn't ask for it by its real name
    let cwd = crate::paths::to_wire(&cwd);
    if cwd == *last {
        return None;
    }

    let mut frame = BytesMut::with_capacity(cwd.len() + 1);
    frame.extend_from_slice(&[MSG_CWD]);
    frame.extend_from_slice(cwd.as_bytes());
    *last = cwd;
    Some(Message::Binary(frame.freeze()))
}

/// Check HTTP Basic Auth against a pre-built expected header value.
///
/// `expected` is the full `"Basic <base64(user:pass)>"` string built once at
/// startup — this function performs a single string comparison with no
/// allocations or decoding.
pub fn check_basic_auth(headers: &HeaderMap, expected: &str) -> bool {
    headers.get("authorization").and_then(|v| v.to_str().ok()).map(|v| v == expected).unwrap_or(false)
}

/// Parse `?arg=<value>&arg=<value>` pairs from a raw query string.
///
/// Only `arg` keys are extracted; all other parameters are ignored.
/// Values are percent-decoded (e.g. `%20` → space, `%2F` → `/`).
///
/// ```
/// // ?arg=-c&arg=ls%20-la  →  vec!["-c", "ls -la"]
/// ```
fn parse_url_args(query: &str) -> Vec<String> {
    if query.is_empty() {
        return vec![];
    }
    query
        .split('&')
        .filter_map(|pair| {
            let (key, val) = pair.split_once('=')?;
            if key == "arg" {
                Some(percent_decode(val))
            } else {
                None
            }
        })
        .collect()
}

/// Percent-decode a URL query value (replaces `%XX` sequences and `+` → space).
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[inline(always)]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_ack_covers_input_the_shell_had_time_to_answer() {
        let mut echo = EchoAck::default();
        assert!(echo.due_at().is_none(), "nothing to acknowledge before input");
        echo.on_input();
        let first_due = echo.due_at().unwrap();
        echo.on_input();
        echo.on_input();
        assert_eq!(echo.due_at(), Some(first_due), "later input doesn't delay the first acknowledgement");
        echo.ack_due();
        assert_eq!(echo.acked, 1);
        assert!(echo.due_at().is_some(), "input received since is scheduled next");
        echo.ack_due();
        assert_eq!(echo.acked, 3);
        assert!(echo.due_at().is_none());
        let Message::Binary(frame) = echo.frame(true) else { panic!("binary frame") };
        assert_eq!(&frame[..], &[MSG_ECHO_ACK, 0, 0, 0, 3, 1]);
    }

    /// A paste into a program that echoes it (`cat`) once hung the session
    /// for good from 16 KiB: an awaited PTY write stopped PTY reads, so `cat`
    /// blocked on output and stopped reading input.
    #[cfg(unix)]
    #[tokio::test]
    async fn big_paste_into_an_echoing_program_does_not_hang() {
        let session = PtySession::spawn("/bin/cat", &[], "", "xterm", None, None).unwrap();
        let (cmd_tx, input) = test_input();
        let (out_tx, mut out_rx) = mpsc::channel(WS_OUT_CAP);
        let pty = tokio::spawn(pty_main_loop(session, input, out_tx, Duration::from_secs(60)));
        let paste = ("x".repeat(99) + "\n").repeat(10 * 1024); // 1 MiB of 100-byte lines
        cmd_tx.send(Bytes::from(paste.clone())).await.unwrap();
        // Ctrl+D ends `cat`, and with it the session, once it has read all of the paste.
        cmd_tx.send(Bytes::from_static(b"\x04")).await.unwrap();
        let mut output = 0;
        let ended = time::timeout(Duration::from_secs(20), async {
            while let Some(msg) = out_rx.recv().await {
                if let Message::Binary(frame) = msg {
                    output += if frame[0] == MSG_OUTPUT { frame.len() - 1 } else { 0 };
                }
            }
        })
        .await;
        pty.abort();
        assert!(ended.is_ok(), "session hung after {output} output bytes");
        // At least cat's copy: macOS drops some of the terminal's own echo while output backs up.
        assert!(output >= paste.len(), "only {output} output bytes");
    }

    /// A status frame waiting on a full outbound queue (slow client) must not
    /// hold keystrokes back from the shell: Ctrl+C has to get through.
    #[cfg(unix)]
    #[tokio::test]
    async fn status_frames_keep_taking_input_while_the_queue_is_full() {
        let session = PtySession::spawn("/bin/cat", &[], "", "xterm", None, None).unwrap();
        let (cmd_tx, mut input) = test_input();
        let (out_tx, _out_rx) = mpsc::channel(1);
        out_tx.try_send(Message::Ping(Bytes::new())).unwrap(); // the client isn't reading
        cmd_tx.send(Bytes::from_static(b"\x03")).await.unwrap();
        let msg = Message::Binary(Bytes::from_static(&[MSG_CWD, b'/']));
        let sent = send(msg, &out_tx, &session, &mut input);
        assert!(time::timeout(Duration::from_millis(300), sent).await.is_err(), "queue is still full");
        assert_eq!((input.echo.received, input.frames.len()), (1, 0), "Ctrl+C was written to the shell meanwhile");
    }

    /// While a program doesn't read its input, the browser still hears from
    /// the server (or it would offer to reconnect), and the acknowledgement
    /// doesn't claim the stuck paste reached the shell.
    #[cfg(unix)]
    #[tokio::test]
    async fn backed_up_input_keeps_acking_without_counting_unwritten_frames() {
        let session = PtySession::spawn("/bin/sleep", &["60".into()], "", "xterm", None, None).unwrap();
        let (cmd_tx, input) = test_input();
        let (out_tx, mut out_rx) = mpsc::channel(WS_OUT_CAP);
        let pty = tokio::spawn(pty_main_loop(session, input, out_tx, Duration::from_secs(60)));
        // Lines: without newlines the driver drops input past one line, unread or not.
        cmd_tx.send(Bytes::from(("x".repeat(99) + "\n").repeat(2560))).await.unwrap();
        let mut acks = vec![];
        let _ = time::timeout(Duration::from_millis(2500), async {
            while let Some(msg) = out_rx.recv().await {
                if let Message::Binary(frame) = msg {
                    if frame[0] == MSG_ECHO_ACK {
                        acks.push(u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]));
                    }
                }
            }
        })
        .await;
        pty.abort();
        assert!(acks.len() >= 2, "an ack about every second while backed up: {acks:?}");
        assert!(acks.iter().all(|&seq| seq == 0), "the paste isn't written yet: {acks:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_zero_ping_interval_turns_pings_off() {
        let session = PtySession::spawn("/bin/sleep", &["60".into()], "", "xterm", None, None).unwrap();
        let (_cmd_tx, input) = test_input();
        let (out_tx, mut out_rx) = mpsc::channel(WS_OUT_CAP);
        let pty = tokio::spawn(pty_main_loop(session, input, out_tx, Duration::ZERO));
        let ping = time::timeout(Duration::from_millis(1200), async {
            while let Some(msg) = out_rx.recv().await {
                if let Message::Ping(_) = msg {
                    return;
                }
            }
            panic!("the session ended");
        });
        assert!(ping.await.is_err(), "no ping is sent");
        pty.abort();
    }

    /// Ctrl+C typed behind a paste into a slow reader waits only for what the
    /// kernel already holds (~64 KiB), not for the rest of the paste: 10k
    /// lines at a few ms each would take most of a minute.
    #[cfg(unix)]
    #[tokio::test]
    async fn ctrl_c_interrupts_a_slow_reader_behind_a_paste() {
        let slow_reader = vec!["-c".into(), "while read l; do sleep 0.001; done".into()];
        let session = PtySession::spawn("/bin/sh", &slow_reader, "", "xterm", None, None).unwrap();
        let (cmd_tx, input) = test_input();
        let (out_tx, mut out_rx) = mpsc::channel(WS_OUT_CAP);
        let pty = tokio::spawn(pty_main_loop(session, input, out_tx, Duration::from_secs(60)));
        tokio::spawn(async move { while out_rx.recv().await.is_some() {} });
        cmd_tx.send(Bytes::from(("x".repeat(99) + "\n").repeat(10 * 1024))).await.unwrap();
        time::sleep(Duration::from_millis(200)).await;
        cmd_tx.send(Bytes::from_static(b"\x03")).await.unwrap();
        // SIGINT ends the reader, and with it the session.
        assert!(time::timeout(Duration::from_secs(10), pty).await.is_ok(), "Ctrl+C waited behind the paste");
    }

    #[test]
    fn lone_ctrl_c_drops_queued_input_but_counts_it() {
        let (_cmd_tx, mut input) = test_input();
        input.queue(Bytes::from(vec![b'x'; 100_000]));
        input.queue(Bytes::from_static(b"ab"));
        input.queue(Bytes::from_static(b"\x03"));
        assert_eq!(input.frames, [Bytes::from_static(b"\x03")]);
        assert_eq!(input.echo.received, 2);
    }

    fn test_input() -> (mpsc::Sender<Bytes>, Input) {
        let (cmd_tx, cmd_rx) = mpsc::channel(PTY_CMD_CAP);
        // The size sender is dropped: no resizes, and that branch is just disabled.
        let (_, resize_rx) = watch::channel((0, 0));
        let (_, drawn_rx) = watch::channel(None);
        (cmd_tx, Input::new(cmd_rx, resize_rx, drawn_rx))
    }

    /// A tunnel takes all output at once, so only the browser's count of what
    /// it drew keeps the output ahead of a keystroke's echo short.
    #[cfg(unix)]
    #[tokio::test]
    async fn output_waits_for_the_browser_to_draw_it() {
        let session = PtySession::spawn("/bin/sh", &["-c".into(), "yes".into()], "", "xterm", None, None).unwrap();
        let (cmd_tx, mut input) = test_input();
        let (drawn_tx, drawn_rx) = watch::channel(Some(0));
        input.drawn_rx = drawn_rx;
        let (out_tx, mut out_rx) = mpsc::channel(WS_OUT_CAP);
        let pty = tokio::spawn(pty_main_loop(session, input, out_tx, Duration::from_secs(60)));
        let mut total = 0;
        for round in 1..=2u32 {
            // Until nothing more comes.
            while let Ok(Some(msg)) = time::timeout(Duration::from_millis(300), out_rx.recv()).await {
                if let Message::Binary(frame) = msg {
                    total += if frame[0] == MSG_OUTPUT { frame.len() as u32 - 1 } else { 0 };
                }
            }
            let limit = round * OUTPUT_WINDOW;
            assert!((limit..limit + 2 * MAX_COALESCE_SIZE as u32).contains(&total), "round {round}: {total} bytes");
            drawn_tx.send_replace(Some(OUTPUT_WINDOW));
        }
        // Input isn't held back by it, but its acknowledgement waits its turn.
        cmd_tx.send(Bytes::from_static(b"x")).await.unwrap();
        assert!(
            time::timeout(Duration::from_millis(300), out_rx.recv()).await.is_err(),
            "acknowledged ahead of output"
        );
        cmd_tx.send(Bytes::from_static(b"\x03")).await.unwrap();
        drawn_tx.send_replace(Some(total));
        let ended = time::timeout(Duration::from_secs(5), async {
            while let Some(msg) = out_rx.recv().await {
                if let Message::Binary(frame) = msg {
                    total += if frame[0] == MSG_OUTPUT { frame.len() as u32 - 1 } else { 0 };
                    drawn_tx.send_replace(Some(total));
                }
            }
        });
        assert!(ended.await.is_ok(), "Ctrl+C didn't reach the shell");
        let _ = pty.await;
    }

    #[test]
    fn origin_allowed_rejects_cross_site_upgrades() {
        let mut cfg = AppConfig { allowed_hosts: vec!["localhost".into()], ..Default::default() };
        let host = Some("127.0.0.1:7681");
        for ok in [None, Some("http://127.0.0.1:7681"), Some("HTTPS://127.0.0.1:7681"), Some("http://localhost:5173")] {
            assert!(origin_allowed(&cfg, ok, host), "{ok:?}");
        }
        assert!(origin_allowed(&cfg, Some("http://[::1]:7681"), Some("[::1]:7681")));
        // Default port only on one side (proxy sends `$host:$server_port`).
        assert!(origin_allowed(&cfg, Some("https://term.example"), Some("term.example:443")));
        assert!(origin_allowed(&cfg, Some("http://term.example:80"), Some("term.example")));
        assert!(!origin_allowed(&cfg, Some("https://term.example"), Some("term.example:80")));
        for bad in ["https://evil.example", "http://127.0.0.1:7681.evil.example", "null", "http://127.0.0.1:8080"] {
            assert!(!origin_allowed(&cfg, Some(bad), host), "{bad}");
        }
        assert!(!origin_allowed(&cfg, Some("http://evil.example"), None));
        cfg.check_origin = true;
        assert!(!origin_allowed(&cfg, None, host));
    }

    fn state_with(config: AppConfig) -> Arc<AppState> {
        Arc::new(AppState {
            config: Arc::new(config),
            client_count: std::sync::atomic::AtomicU32::new(0),
            shutdown_tx: tokio::sync::watch::channel(false).0,
            expected_auth: None,
            custom_index: None,
            mcp_transmitters: Default::default(),
            watch_sessions: Default::default(),
            lsp: Default::default(),
        })
    }

    /// Finding #8: every rejected or finished client must give its slot back,
    /// or `--once` / `--max-clients` lock out the real user for good.
    #[test]
    fn client_slot_is_released_on_drop() {
        let count = |s: &AppState| s.client_count.load(std::sync::atomic::Ordering::SeqCst);

        let once = state_with(AppConfig { once: true, ..Default::default() });
        let first = ClientSlot::acquire(&once).expect("first client");
        assert!(ClientSlot::acquire(&once).is_none(), "--once admits a single client");
        assert_eq!(count(&once), 1, "a refused acquire must not leak");
        drop(first);
        assert_eq!(count(&once), 0);
        assert!(ClientSlot::acquire(&once).is_some(), "slot is reusable after release");

        let max = state_with(AppConfig { max_clients: 2, ..Default::default() });
        let slots = [ClientSlot::acquire(&max), ClientSlot::acquire(&max), ClientSlot::acquire(&max)];
        assert_eq!(slots.iter().filter(|s| s.is_some()).count(), 2);
        assert_eq!(count(&max), 2);
        drop(slots);
        assert_eq!(count(&max), 0);
    }
}
