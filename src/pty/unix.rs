use nix::libc;
use nix::pty::{openpty, OpenptyResult, Winsize};
use nix::sys::signal::{self, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag};
use nix::unistd::{self, ForkResult, Pid};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;

/// A PTY session: a child shell process connected to a pseudo-terminal.
///
/// The master fd is held as a non-blocking [`AsyncFd`] so Tokio can drive
/// reads and writes without blocking the executor thread.
///
/// On [`Drop`] the child receives `SIGHUP` and is reaped via `waitpid`.
pub struct PtySession {
    master: AsyncFd<OwnedFd>,
    child_pid: Pid,
}

impl PtySession {
    /// Spawn a new shell inside a fresh PTY.
    ///
    /// # Arguments
    ///
    /// * `shell`       – path to the shell executable (e.g. `/bin/bash`)
    /// * `shell_args`  – extra argv appended after `argv[0]`; populated from
    ///                   URL `?arg=` query params when `url_arg` is enabled
    /// * `cwd`         – working directory; empty means inherit from parent
    /// * `term_type`   – value for the `TERM` environment variable
    /// * `uid`         – if `Some(u)`, call `setuid(u)` in the child before exec
    /// * `gid`         – if `Some(g)`, call `setgid(g)` in the child before exec
    ///                   (applied before `uid` so the process still has privilege
    ///                   to change its own GID)
    ///
    /// # Child process sequence
    ///
    /// 1. `setsid()` — become a process-group and session leader
    /// 2. `TIOCSCTTY` — acquire the slave as the controlling terminal
    /// 3. `dup2` slave → stdin / stdout / stderr
    /// 4. optionally `chdir(cwd)`
    /// 5. optionally `setgid(gid)` then `setuid(uid)` (privilege drop)
    /// 6. `execve(shell, argv, env)` — replace image with the shell
    pub fn spawn(
        shell: &str,
        shell_args: &[String],
        cwd: &str,
        term_type: &str,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> io::Result<Self> {
        let OpenptyResult { master, slave } =
            openpty(None, None).map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

        match unsafe { unistd::fork() }.map_err(|e| io::Error::new(io::ErrorKind::Other, e))? {
            // ── Child ─────────────────────────────────────────────────────────
            ForkResult::Child => {
                // Master fd is not needed in the child; drop it so the parent
                // detects EOF when the shell exits.
                drop(master);

                unsafe {
                    // Detach from any existing session and become the leader of a new one.
                    libc::setsid();
                    // Acquire the slave as the controlling terminal.
                    libc::ioctl(slave.as_raw_fd(), libc::TIOCSCTTY as _, 0i32);
                    // Wire stdin / stdout / stderr to the slave PTY.
                    libc::dup2(slave.as_raw_fd(), libc::STDIN_FILENO);
                    libc::dup2(slave.as_raw_fd(), libc::STDOUT_FILENO);
                    libc::dup2(slave.as_raw_fd(), libc::STDERR_FILENO);
                }
                // The slave fd is now referenced via 0 / 1 / 2; drop the original.
                drop(slave);

                if !cwd.is_empty() {
                    if let Err(e) = std::env::set_current_dir(cwd) {
                        eprintln!("PTY: Failed to chdir to '{}': {}", cwd, e);
                        std::process::exit(1);
                    }
                }

                // ── Privilege drop ─────────────────────────────────────────────
                // GID must be dropped first while we still have the privilege to do so.
                if let Some(g) = gid {
                    let ret = unsafe { libc::setgid(g) };
                    if ret != 0 {
                        eprintln!("PTY: Failed to setgid({}): {}", g, std::io::Error::last_os_error());
                        std::process::exit(1);
                    }
                }
                if let Some(u) = uid {
                    let ret = unsafe { libc::setuid(u) };
                    if ret != 0 {
                        eprintln!("PTY: Failed to setuid({}): {}", u, std::io::Error::last_os_error());
                        std::process::exit(1);
                    }
                }

                // ── Build argv ─────────────────────────────────────────────────
                let c_shell = match CString::new(shell) {
                    Ok(s) => s,
                    Err(_) => {
                        eprintln!("PTY: Shell path contains invalid characters: {}", shell);
                        std::process::exit(1);
                    }
                };

                // argv[0] is the shell path; the rest come from URL ?arg= params.
                let mut argv: Vec<CString> = Vec::with_capacity(1 + shell_args.len());
                argv.push(c_shell.clone());
                for arg in shell_args {
                    // Silently skip args that contain interior NUL bytes (they
                    // cannot be represented as C strings and would be misleading).
                    if let Ok(s) = CString::new(arg.as_str()) {
                        argv.push(s);
                    }
                }

                // ── Build envp ─────────────────────────────────────────────────
                // Inherit the full parent environment, overriding TERM.
                let c_term = CString::new(format!("TERM={}", term_type)).unwrap();
                let env_vars: Vec<CString> = std::env::vars()
                    .filter(|(k, _)| k != "TERM")
                    .map(|(k, v)| CString::new(format!("{}={}", k, v)).unwrap())
                    .chain(std::iter::once(c_term))
                    .collect();

                // execve replaces the child image; if it returns, something went
                // badly wrong — exit immediately so the master EOF fires.
                let _ = unistd::execve(&c_shell, &argv, &env_vars);
                std::process::exit(1);
            }

            // ── Parent ────────────────────────────────────────────────────────
            ForkResult::Parent { child } => {
                // Slave fd is only needed in the child; releasing it here ensures
                // the parent does not hold a reference that delays EOF propagation
                // when all child file descriptors close.
                drop(slave);

                // Set master fd non-blocking so AsyncFd can poll it without
                // blocking the Tokio executor thread.
                let raw = master.as_raw_fd();
                unsafe {
                    let flags = libc::fcntl(raw, libc::F_GETFL);
                    if flags < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                // SAFETY: `master` is an OwnedFd moved into the AsyncFd, so the fd stays
                // open and unchanged until the AsyncFd drops it.
                let async_fd = unsafe { AsyncFd::register(master) }.map_err(io::Error::from)?;

                Ok(PtySession { master: async_fd, child_pid: child })
            }
        }
    }

    /// Read PTY output into `buf` (async, non-blocking).
    ///
    /// Returns the number of bytes read, or an error if the shell has exited
    /// (typically `EIO` on Linux once all slave-side fds close).
    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.master.ready(Interest::READABLE).await?;
            match guard.try_io(|fd| {
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }

    /// Write as much of `data` to the PTY master as the kernel takes now,
    /// delivering it to the shell as if typed; waits until it takes some.
    /// Returns the bytes written. Cancel safe: nothing is written unless the
    /// future completes, so it can race PTY reads in a `select!`. Callers
    /// must not await a whole large write while not reading: a program that
    /// echoes its input (`cat`) stops reading once its output backs up.
    pub async fn write_some(&self, data: &[u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.master.ready(Interest::WRITABLE).await?;
            match guard.try_io(|fd| {
                let n = unsafe { libc::write(fd.as_raw_fd(), data.as_ptr() as *const libc::c_void, data.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }

    /// The shell's current working directory, or `None` if it cannot be read.
    ///
    /// Read from the kernel, which updates it on every `cd`. Reading the shell's
    /// own cwd rather than parsing OSC 7 means the explorer's auto-cd works with
    /// any shell and needs no `PROMPT_COMMAND`/shell integration. Neither lookup
    /// is disk I/O, so it is cheap enough to call from the async PTY task.
    #[cfg(not(target_os = "macos"))]
    pub fn cwd(&self) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{}/cwd", self.child_pid)).ok()
    }

    #[cfg(target_os = "macos")]
    pub fn cwd(&self) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: a plain C struct, for which all zeroes is a valid value.
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as libc::c_int;
        // SAFETY: the kernel writes at most `size` bytes to `info`.
        let written = unsafe {
            libc::proc_pidinfo(
                self.child_pid.as_raw(),
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&raw mut info).cast::<libc::c_void>(),
                size,
            )
        };
        if written < size {
            return None;
        }
        let path = &info.pvi_cdir.vip_path;
        // SAFETY: the same memory; libc models this char[1024] as nested arrays.
        let bytes = unsafe { std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), std::mem::size_of_val(path)) };
        let len = bytes.iter().position(|&b| b == 0)?;
        (len > 0).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..len])))
    }

    /// Whether the program reading the terminal hides what is typed: a line
    /// read with echo off, as password prompts do (sudo, ssh, getpass,
    /// `read -s`). Line editors and full-screen programs turn off canonical
    /// mode as well, so they don't count. On Linux and macOS the master reports the
    /// slave's termios.
    pub fn hides_input(&self) -> bool {
        use nix::sys::termios::{tcgetattr, LocalFlags};
        tcgetattr(self.master.get_ref())
            .map(|t| t.local_flags.contains(LocalFlags::ICANON) && !t.local_flags.contains(LocalFlags::ECHO))
            .unwrap_or(false)
    }

    /// Resize the PTY window (columns × rows).
    ///
    /// The kernel sends `SIGWINCH` to the shell's foreground process group
    /// automatically — no manual signal needed.
    pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        let ws = Winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        let ret = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // Send SIGHUP to ask the shell to terminate gracefully.
        let _ = signal::kill(self.child_pid, Signal::SIGHUP);

        // Reap the child to prevent zombie accumulation.  PtySession uses raw
        // fork(), so tokio has no knowledge of this PID and won't reap it.
        // Try a non-blocking waitpid first (child may already be dead).
        match waitpid(self.child_pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(nix::sys::wait::WaitStatus::StillAlive) | Err(_) => {
                // Child hasn't exited yet — spawn a detached thread to block
                // on waitpid so the zombie is reaped once the shell exits.
                let pid = self.child_pid;
                std::thread::spawn(move || {
                    let _ = waitpid(pid, None);
                });
            }
            Ok(_) => {} // already reaped
        }
    }
}
