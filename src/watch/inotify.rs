//! Linux: one inotify instance multiplexes every watch of a session.

use nix::errno::Errno;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor};
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use tokio::io::unix::AsyncFd;

use super::{is_noise, MAX_WATCHES};

/// Directory-level mutations the explorer tree can actually render.
///
/// The tree shows names and types only, so writes and attribute changes
/// (`IN_MODIFY`, `IN_CLOSE_WRITE`, `IN_ATTRIB`) are left out: a log or a build
/// would otherwise make the browser list the directory again several times a second.
/// `IN_ONLYDIR` makes a watch on a non-directory an error instead of a surprise.
const WATCH_FLAGS: AddWatchFlags = AddWatchFlags::IN_CREATE
    .union(AddWatchFlags::IN_DELETE)
    .union(AddWatchFlags::IN_MOVED_FROM)
    .union(AddWatchFlags::IN_MOVED_TO)
    .union(AddWatchFlags::IN_DELETE_SELF)
    .union(AddWatchFlags::IN_MOVE_SELF)
    .union(AddWatchFlags::IN_ONLYDIR);

/// `AsyncFd` needs `AsRawFd`; nix's `Inotify` only exposes `AsFd`. This newtype
/// bridges the two and keeps ownership of the fd, so dropping the session task
/// closes the instance and the kernel releases every watch it held.
struct WatchFd(Inotify);

impl AsRawFd for WatchFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_fd().as_raw_fd()
    }
}

/// The watch set for one session: an inotify instance plus the descriptor
/// bookkeeping needed to map an event back to the directory the UI asked about.
pub(super) struct Watches {
    fd: AsyncFd<WatchFd>,
    by_path: HashMap<String, WatchDescriptor>,
    by_wd: HashMap<WatchDescriptor, HashSet<String>>,
}

impl Watches {
    pub(super) fn new() -> Result<Self, Errno> {
        // IN_NONBLOCK is required: AsyncFd must never block the runtime thread.
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?;
        // SAFETY: WatchFd owns the inotify fd, which stays open until the AsyncFd drops it.
        let fd = unsafe { AsyncFd::register(WatchFd(inotify)) }
            .map_err(|e| Errno::from_raw(std::io::Error::from(e).raw_os_error().unwrap_or(Errno::EINVAL as i32)))?;
        Ok(Self { fd, by_path: HashMap::new(), by_wd: HashMap::new() })
    }

    /// Make the watch set exactly `desired`, adding and removing the difference.
    ///
    /// Re-watching an unchanged directory would churn kernel descriptors on every
    /// folder toggle, so only the delta is applied.
    pub(super) fn sync(&mut self, desired: &[String]) {
        let wanted: HashSet<&str> = desired.iter().map(String::as_str).collect();

        let stale: Vec<String> = self.by_path.keys().filter(|path| !wanted.contains(path.as_str())).cloned().collect();
        for path in stale {
            self.remove(&path);
        }

        for path in desired {
            if self.by_path.contains_key(path) || self.by_path.len() >= MAX_WATCHES {
                continue;
            }
            match self.fd.get_ref().0.add_watch(path.as_str(), WATCH_FLAGS) {
                Ok(wd) => {
                    self.by_path.insert(path.clone(), wd);
                    self.by_wd.entry(wd).or_default().insert(path.clone());
                }
                // A directory can vanish between the UI listing it and this call.
                Err(e) => tracing::debug!(path = %path, error = %e, "inotify watch failed"),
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
        let mut guard = self.fd.readable().await.ok()?;
        Some(drain_events(&self.fd.get_ref().0, &mut self.by_wd, &mut self.by_path, &mut guard))
    }

    fn remove(&mut self, path: &str) {
        let Some(wd) = self.by_path.remove(path) else {
            return;
        };
        let remove_watch = match self.by_wd.get_mut(&wd) {
            Some(paths) => {
                paths.remove(path);
                paths.is_empty()
            }
            None => true,
        };
        if remove_watch {
            self.by_wd.remove(&wd);
            let _ = self.fd.get_ref().0.rm_watch(wd);
        }
    }
}

/// Drain every queued event, returning the directories that changed.
///
/// Reads until `EAGAIN` before clearing readiness — leaving events queued would
/// make `AsyncFd` report ready again immediately and spin the task.
///
/// Takes the watch set's fields separately rather than `&mut Watches`: the ready
/// guard already borrows `Watches::fd`, so the descriptor maps must be borrowed
/// as disjoint fields.
fn drain_events(
    inotify: &Inotify,
    by_wd: &mut HashMap<WatchDescriptor, HashSet<String>>,
    by_path: &mut HashMap<String, WatchDescriptor>,
    guard: &mut tokio::io::unix::AsyncFdReadyGuard<'_, WatchFd>,
) -> HashSet<String> {
    let mut changed = HashSet::new();
    loop {
        match inotify.read_events() {
            Ok(events) => {
                for ev in events {
                    if ev.mask.contains(AddWatchFlags::IN_Q_OVERFLOW) {
                        tracing::warn!("inotify queue overflowed; refreshing watched directories");
                        changed.extend(by_path.keys().cloned());
                        continue;
                    }
                    // The kernel dropped this watch; forget it so `sync` can re-add it.
                    if ev.mask.contains(AddWatchFlags::IN_IGNORED) {
                        if let Some(paths) = by_wd.remove(&ev.wd) {
                            for path in paths {
                                by_path.remove(&path);
                            }
                        }
                        continue;
                    }
                    let name_is_noise = ev.name.as_ref().and_then(|n| n.to_str()).is_some_and(is_noise);
                    if name_is_noise {
                        continue;
                    }
                    if let Some(paths) = by_wd.get(&ev.wd) {
                        changed.extend(paths.iter().cloned());
                    }
                }
            }
            Err(Errno::EAGAIN) => {
                guard.clear_ready();
                break;
            }
            Err(e) => {
                tracing::warn!(error = %e, "inotify read failed");
                guard.clear_ready();
                break;
            }
        }
    }
    changed
}
