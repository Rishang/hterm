//! macOS and Windows: the `notify` crate, which calls back on its own thread.

use notify::{event::ModifyKind, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

use super::{is_noise, MAX_WATCHES};
use crate::paths;

/// Events waiting for the session. Past this, the session lists every watched
/// directory again instead of remembering each change.
const QUEUE: usize = 1024;

struct Watched {
    /// What the watcher was given.
    dir: PathBuf,
    /// What events name: FSEvents reports `/private/var` for `/var`.
    canonical: PathBuf,
}

/// The watch set for one session, keyed by the path the UI asked about.
pub(super) struct Watches {
    watcher: RecommendedWatcher,
    by_path: HashMap<String, Watched>,
    events: mpsc::Receiver<Vec<PathBuf>>,
    /// Events were lost, so any directory may have changed.
    missed: std::sync::Arc<tokio::sync::Notify>,
}

impl Watches {
    pub(super) fn new() -> notify::Result<Self> {
        let (tx, events) = mpsc::channel(QUEUE);
        let missed = std::sync::Arc::new(tokio::sync::Notify::new());
        let on_miss = missed.clone();
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
            Ok(event) if !event.need_rescan() => {
                if renders(&event.kind) && tx.try_send(event.paths).is_err() {
                    on_miss.notify_one();
                }
            }
            _ => on_miss.notify_one(),
        })?;
        Ok(Self { watcher, by_path: HashMap::new(), events, missed })
    }

    /// Make the watch set exactly `desired`, adding and removing the difference.
    pub(super) fn sync(&mut self, desired: &[String]) {
        let wanted: HashSet<&str> = desired.iter().map(String::as_str).collect();
        // A directory that was deleted and made again needs a new watch.
        let stale: Vec<String> = self
            .by_path
            .iter()
            .filter(|(path, watched)| !wanted.contains(path.as_str()) || !watched.dir.is_dir())
            .map(|(path, _)| path.clone())
            .collect();
        for path in stale {
            if let Some(watched) = self.by_path.remove(&path) {
                let _ = self.watcher.unwatch(&watched.dir);
            }
        }

        for path in desired {
            if self.by_path.contains_key(path) || self.by_path.len() >= MAX_WATCHES {
                continue;
            }
            let Some(dir) = paths::safe_path(path).filter(|dir| dir.is_dir()) else { continue };
            match self.watcher.watch(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    let canonical = paths::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
                    self.by_path.insert(path.clone(), Watched { dir, canonical });
                }
                // A directory can vanish between the UI listing it and this call.
                Err(e) => tracing::debug!(path = %path, error = %e, "watch failed"),
            }
        }

        if desired.len() > MAX_WATCHES {
            tracing::warn!(
                requested = desired.len(),
                cap = MAX_WATCHES,
                "watch cap reached; deeper directories will not report changes"
            );
        }
    }

    /// Waits for changes and returns the directories they are in (none if only
    /// noise changed), or `None` once watching has failed. Cancel safe.
    pub(super) async fn changed(&mut self) -> Option<HashSet<String>> {
        tokio::select! {
            () = self.missed.notified() => Some(self.by_path.keys().cloned().collect()),
            changed = self.events.recv() => {
                let changed = changed?;
                Some(changed.iter().flat_map(|path| self.directories_of(path)).cloned().collect())
            }
        }
    }

    /// The watched directories a change to `path` shows up in: the one it is
    /// in, and `path` itself when that was deleted or moved.
    fn directories_of<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a String> {
        let noise = path.file_name().and_then(|name| name.to_str()).is_some_and(is_noise);
        self.by_path
            .iter()
            .filter(move |(_, watched)| {
                [&watched.dir, &watched.canonical]
                    .into_iter()
                    .any(|dir| path == dir || path.parent() == Some(dir.as_path()))
            })
            .filter(move |_| !noise)
            .map(|(path, _)| path)
    }
}

/// Changes the explorer tree shows: names and types, but not writes or attributes.
fn renders(kind: &EventKind) -> bool {
    match kind {
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => true,
        EventKind::Any | EventKind::Modify(ModifyKind::Any) => cfg!(target_os = "macos"),
        _ => false,
    }
}
