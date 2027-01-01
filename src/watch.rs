//! Filesystem change notifications for the file explorer — native watchers over SSE.
//!
//! The browser opens one persistent stream at GET `/api/files/watch` and POSTs
//! the set of directories its tree currently has expanded. The OS wakes the
//! session task only when one of those directories actually changes, so an idle
//! session costs no CPU, no syscalls, and no polling traffic. This is why the
//! explorer notices `rm`/`mv`/`touch` typed in a terminal tab without the UI
//! ever asking "did anything change?".
//!
//! Watches are **non-recursive and demand-driven**: only the expanded
//! directories are reported. A recursive watch on a project root would cost
//! thousands of kernel watch descriptors for `node_modules`/`target` and report
//! churn nobody is looking at. `MAX_WATCHES` bounds the set regardless.
//!
//! The watching itself is per platform: inotify on Linux, and the `notify` crate
//! (FSEvents, ReadDirectoryChangesW) on macOS and Windows.

use axum::{
    extract::{Query, State},
    response::{
        sse::{Event, Sse},
        IntoResponse,
    },
    routing::{get, MethodRouter},
    Json,
};
use futures::stream::Stream;
use serde::Deserialize;
use std::collections::HashSet;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::mpsc;
use tokio::time::{sleep_until, Duration, Instant};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use crate::tools;
use crate::ws::AppState;

#[cfg(target_os = "linux")]
mod inotify;
#[cfg(not(target_os = "linux"))]
mod native;

#[cfg(target_os = "linux")]
use inotify::Watches;
#[cfg(not(target_os = "linux"))]
use native::Watches;

/// Upper bound on kernel watch descriptors per session. Deep trees stop adding
/// watches here rather than exhausting `fs.inotify.max_user_watches`.
const MAX_WATCHES: usize = 512;
const MAX_SESSIONS: usize = 32;

/// Events inside one burst (an editor save, `git checkout`, a build) are
/// coalesced into a single SSE message. The deadline is set once per burst, not
/// extended per event, so sustained write activity still reports on schedule.
const DEBOUNCE: Duration = Duration::from_millis(150);

/// Filenames whose churn would wake the UI without changing what it shows.
///
/// Editors and VCS tools rewrite these constantly; a `git status` or a Vim save
/// would otherwise re-list a directory several times. Tune this list to change
/// how chatty the explorer is.
fn is_noise(name: &str) -> bool {
    name.ends_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.ends_with(".tmp")
        || name.starts_with(".#")
        || name.starts_with("4913") // Vim's atomic-write probe file
}

/// Owns the watcher for one SSE session.
///
/// Exits when `dirs_rx` closes — the session's sender lives in
/// `AppState::watch_sessions` and is removed by [`WatchStream::drop`], so a
/// client disconnect tears the watcher down and releases its watches.
async fn run_session(mut watches: Watches, mut dirs_rx: mpsc::Receiver<Vec<String>>, events_tx: mpsc::Sender<Event>) {
    let mut pending: HashSet<String> = HashSet::new();
    let mut deadline: Option<Instant> = None;

    loop {
        tokio::select! {
            desired = dirs_rx.recv() => {
                match desired {
                    Some(desired) => {
        if desired.len() > MAX_WATCHES {
            tracing::warn!(
                requested = desired.len(),
                cap = MAX_WATCHES,
                "watch cap reached; deeper directories will not report changes"
            );
        }
                        watches.sync(&desired);
                    }
                    None => break,
                }
            }
            changed = watches.changed() => {
                let Some(changed) = changed else { break };
                if !changed.is_empty() {
                    // Set the deadline once per burst so continuous writes cannot
                    // postpone delivery indefinitely.
                    if pending.is_empty() {
                        deadline = Some(Instant::now() + DEBOUNCE);
                    }
                    pending.extend(changed);
                }
            }
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                deadline = None;
                let dirs: Vec<String> = pending.drain().collect();
                let payload = serde_json::json!({ "dirs": dirs }).to_string();
                if events_tx.send(Event::default().event("change").data(payload)).await.is_err() {
                    break;
                }
            }
        }
    }
}

// ── SSE session lifecycle ─────────────────────────────────────────────────────

/// Removes the session's command channel when the SSE connection is dropped.
/// Closing that channel is what stops [`run_session`] and frees its watches.
struct WatchStream {
    inner: ReceiverStream<Event>,
    session_id: String,
    state: Arc<AppState>,
}

impl Stream for WatchStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx).map(|opt| opt.map(Ok))
    }
}

impl Drop for WatchStream {
    fn drop(&mut self) {
        if let Ok(mut map) = self.state.watch_sessions.write() {
            map.remove(&self.session_id);
        }
        tracing::debug!(session_id = %self.session_id, "file watch session removed");
    }
}

// ── Handlers ──────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct WatchSessionQuery {
    #[serde(rename = "sessionId")]
    session_id: String,
}

#[derive(Deserialize)]
struct WatchDirsRequest {
    /// Absolute directory paths the client wants change events for. Replaces the
    /// session's previous set rather than adding to it.
    paths: Vec<String>,
}

/// `GET /api/files/watch` — open the change stream.
///
/// Emits an `endpoint` event with the URL to POST the watched-directory set to,
/// mirroring the MCP SSE handshake, then `change` events carrying
/// `{ "dirs": [...] }`.
async fn watch_sse_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, axum::http::StatusCode> {
    if !tools::check_auth(&state, &headers) {
        return Err(axum::http::StatusCode::UNAUTHORIZED);
    }

    let watches = match Watches::new() {
        Ok(watches) => watches,
        Err(e) => {
            tracing::warn!(error = %e, "file watcher unavailable; file watching disabled");
            return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
        }
    };

    let session_id = Uuid::new_v4().to_string();
    // Bounded channels cap memory if the browser stalls; a dropped `change`
    // event only delays a re-list, and the next event supersedes it.
    let (events_tx, events_rx) = mpsc::channel(16);
    let (dirs_tx, dirs_rx) = mpsc::channel(4);

    let mut sessions = state.watch_sessions.write().unwrap_or_else(|e| e.into_inner());
    if sessions.len() >= MAX_SESSIONS {
        return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }
    sessions.insert(session_id.clone(), dirs_tx);
    drop(sessions);

    let endpoint = format!("{}/api/files/watch?sessionId={}", state.config.base_path, session_id);
    let _ = events_tx.try_send(Event::default().event("endpoint").data(&endpoint));

    tokio::spawn(run_session(watches, dirs_rx, events_tx));
    tracing::debug!(session_id = %session_id, "file watch session opened");

    Ok(Sse::new(WatchStream { inner: ReceiverStream::new(events_rx), session_id, state: Arc::clone(&state) })
        .keep_alive(axum::response::sse::KeepAlive::new().text("ping")))
}

/// `POST /api/files/watch?sessionId=…` — declare the directories to watch.
async fn watch_dirs_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(query): Query<WatchSessionQuery>,
    Json(req): Json<WatchDirsRequest>,
) -> impl IntoResponse {
    if !tools::check_auth(&state, &headers) {
        return axum::http::StatusCode::UNAUTHORIZED;
    }

    let sender = state.watch_sessions.read().unwrap_or_else(|e| e.into_inner()).get(&query.session_id).cloned();

    let Some(sender) = sender else {
        return axum::http::StatusCode::NOT_FOUND;
    };
    // Only absolute paths are watchable, matching the rest of the files API.
    let paths: Vec<String> = req.paths.into_iter().filter(|p| p.starts_with('/')).collect();

    match sender.send(paths).await {
        Ok(_) => axum::http::StatusCode::NO_CONTENT,
        Err(_) => axum::http::StatusCode::GONE,
    }
}

pub fn routes() -> MethodRouter<Arc<AppState>> {
    get(watch_sse_handler).post(watch_dirs_handler)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The next changed directories, skipping reports without any.
    async fn next(watches: &mut Watches) -> HashSet<String> {
        let changed = async {
            loop {
                let changed = watches.changed().await.expect("still watching");
                if !changed.is_empty() {
                    return changed;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), changed).await.expect("a change is reported")
    }

    /// Lets the watch start, and drops what came before: FSEvents may still
    /// report the directories' own creation.
    async fn settle(watches: &mut Watches) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        while tokio::time::timeout(Duration::from_millis(300), watches.changed()).await.is_ok() {}
    }

    #[tokio::test]
    async fn changes_are_reported_for_the_path_that_was_asked_for() {
        let root = std::env::temp_dir().join(format!("hterm-watch-{}", Uuid::new_v4()));
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let (wire_a, wire_b) = (crate::paths::to_wire(&a), crate::paths::to_wire(&b));
        let mut watches = Watches::new().unwrap();
        watches.sync(&[wire_a.clone(), wire_b.clone()]);
        settle(&mut watches).await;

        std::fs::write(a.join("new.txt"), "x").unwrap();
        assert_eq!(next(&mut watches).await, HashSet::from([wire_a]));

        // Only what is still asked for is reported.
        watches.sync(std::slice::from_ref(&wire_b));
        settle(&mut watches).await;
        std::fs::remove_file(a.join("new.txt")).unwrap();
        std::fs::write(b.join("new.txt"), "x").unwrap();
        assert_eq!(next(&mut watches).await, HashSet::from([wire_b]));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Windows refuses to rename a folder while anything below it is open.
    #[tokio::test]
    async fn watching_nested_folders_reports_each_and_lets_them_be_renamed() {
        let root = std::env::temp_dir().join(format!("hterm-watch-{}", Uuid::new_v4()));
        let sub = root.join("a").join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let wires: Vec<String> = [&root, &root.join("a"), &sub].map(|dir| crate::paths::to_wire(dir)).into();
        let mut watches = Watches::new().unwrap();
        watches.sync(&wires);
        settle(&mut watches).await;

        std::fs::write(sub.join("new.txt"), "x").unwrap();
        assert_eq!(next(&mut watches).await, HashSet::from([wires[2].clone()]));

        settle(&mut watches).await;
        std::fs::rename(root.join("a"), root.join("b")).unwrap();
        assert!(next(&mut watches).await.contains(&wires[0]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changes_behind_a_link_are_reported_for_the_link() {
        let root = std::env::temp_dir().join(format!("hterm-watch-{}", Uuid::new_v4()));
        let (shown, real, link) = (root.join("shown"), root.join("real"), root.join("shown/link"));
        std::fs::create_dir_all(&shown).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let wires: Vec<String> = [&shown, &link].map(|dir| crate::paths::to_wire(dir)).into();
        let mut watches = Watches::new().unwrap();
        watches.sync(&wires);
        settle(&mut watches).await;
        std::fs::write(link.join("new.txt"), "x").unwrap();
        assert_eq!(next(&mut watches).await, HashSet::from([wires[1].clone()]));
        std::fs::remove_dir_all(root).unwrap();
    }
}
