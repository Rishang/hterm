//! macOS and Windows: the `notify` crate, which calls back on its own thread.
//!
//! Only the topmost folders are watched, with everything below them, and events
//! for folders nobody asked about are dropped in the callback. A watch per
//! folder would stop Windows from renaming the folders above it, and would
//! restart the event stream on macOS each time one is added.

use notify::{event::ModifyKind, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;

use super::{is_noise, MAX_WATCHES};
use crate::paths;

/// The watch set for one session.
pub(super) struct Watches {
    watcher: RecommendedWatcher,
    /// The folders given to the watcher: those with no other asked folder above them.
    tops: HashSet<PathBuf>,
    shared: Arc<Shared>,
}

/// What the watcher's thread and the session both use.
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Notify,
}

#[derive(Default)]
struct State {
    /// Real folder → the paths the UI asked for it by; links give it several.
    asked: HashMap<PathBuf, Vec<String>>,
    changed: HashSet<String>,
    /// Asked folders that were deleted, which ends a watch on them.
    removed: HashSet<PathBuf>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn on_event(&self, event: notify::Result<notify::Event>) {
        let mut state = self.lock();
        let State { asked, changed, removed } = &mut *state;
        match event {
            Ok(event) if !event.need_rescan() => {
                if !renders(&event.kind) {
                    return;
                }
                for path in &event.paths {
                    if matches!(event.kind, EventKind::Remove(_)) && asked.contains_key(path) {
                        removed.insert(path.clone());
                    }
                    if path.file_name().and_then(|name| name.to_str()).is_some_and(is_noise) {
                        continue;
                    }
                    // A change shows in the folder it is in, and in the path itself when that was deleted or moved.
                    let folders = [Some(path.as_path()), path.parent()].into_iter().flatten();
                    changed.extend(folders.filter_map(|folder| asked.get(folder)).flatten().cloned());
                }
            }
            // Events were lost, so any folder may have changed.
            _ => changed.extend(asked.values().flatten().cloned()),
        }
        if !changed.is_empty() {
            self.wake.notify_one();
        }
    }
}

impl Watches {
    pub(super) fn new() -> notify::Result<Self> {
        let shared = Arc::new(Shared::default());
        let events = shared.clone();
        let watcher = notify::recommended_watcher(move |event| events.on_event(event))?;
        Ok(Self { watcher, tops: HashSet::new(), shared })
    }

    /// Make the watch set exactly `desired`, adding and removing the difference.
    pub(super) fn sync(&mut self, desired: &[String]) {
        let mut asked: HashMap<PathBuf, Vec<String>> = HashMap::new();
        for path in desired.iter().take(MAX_WATCHES) {
            // A directory can vanish between the UI listing it and this call.
            let real = paths::safe_path(path).and_then(|dir| paths::canonicalize(&dir).ok());
            if let Some(real) = real.filter(|dir| dir.is_dir()) {
                asked.entry(real).or_default().push(path.clone());
            }
        }
        let tops: HashSet<PathBuf> = asked.keys().filter(|dir| !has_ancestor_in(dir, &asked)).cloned().collect();

        let removed = {
            let mut state = self.shared.lock();
            state.asked = asked;
            std::mem::take(&mut state.removed)
        };
        // A folder that was deleted and made again needs a new watch.
        let stale: Vec<PathBuf> =
            self.tops.iter().filter(|dir| !tops.contains(*dir) || removed.contains(*dir)).cloned().collect();
        for dir in stale {
            let _ = self.watcher.unwatch(&dir);
            self.tops.remove(&dir);
        }
        for dir in tops {
            if self.tops.contains(&dir) {
                continue;
            }
            match self.watcher.watch(&dir, RecursiveMode::Recursive) {
                Ok(()) => {
                    self.tops.insert(dir);
                }
                Err(e) => tracing::warn!(path = %dir.display(), error = %e, "watch failed"),
            }
        }
    }

    /// Waits for changes and returns the directories they are in, possibly
    /// none. Cancel safe. Never `None`: losing events is reported as a change.
    pub(super) async fn changed(&mut self) -> Option<HashSet<String>> {
        self.shared.wake.notified().await;
        Some(std::mem::take(&mut self.shared.lock().changed))
    }
}

fn has_ancestor_in(dir: &Path, asked: &HashMap<PathBuf, Vec<String>>) -> bool {
    dir.ancestors().skip(1).any(|above| asked.contains_key(above))
}

/// Changes the explorer tree shows: names and types, but not writes or attributes.
fn renders(kind: &EventKind) -> bool {
    match kind {
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => true,
        EventKind::Any | EventKind::Modify(ModifyKind::Any) => cfg!(target_os = "macos"),
        _ => false,
    }
}
