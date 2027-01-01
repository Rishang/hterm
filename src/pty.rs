//! A shell connected to a pseudo-terminal: openpty/fork on Unix, ConPTY on
//! Windows. Both modules export a `PtySession` with the same methods.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::PtySession;
#[cfg(windows)]
pub use windows::PtySession;
