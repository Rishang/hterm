//! Windows pseudo-terminals (ConPTY, Windows 10 1809 and later).
//!
//! ConPTY talks over pipes that can't be polled, so a thread reads, a thread
//! writes, and a third waits for the shell to exit.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use bytes::{Buf, Bytes};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, S_OK};
use windows_sys::Win32::System::Console::{ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES,
    STARTUPINFOEXW,
};

/// Bytes moved by one pipe read or write.
const CHUNK: usize = 8 * 1024;
/// Chunks waiting between a pipe thread and the session. Kept small, so that a
/// slow client holds the shell back and Ctrl+C doesn't queue behind a paste.
const QUEUE: usize = 2;
const DEFAULT_SIZE: COORD = COORD { X: 80, Y: 24 };

/// A PTY session: a shell process connected to a pseudo-console.
///
/// On [`Drop`] the shell is ended, which closes the pseudo-console and with it
/// every program still attached to it.
pub struct PtySession {
    console: Arc<Console>,
    process: Arc<OwnedHandle>,
    output: AsyncMutex<Output>,
    input: mpsc::Sender<Vec<u8>>,
    start_dir: Option<PathBuf>,
}

struct Output {
    chunks: mpsc::Receiver<Bytes>,
    rest: Bytes,
}

/// The pseudo-console, `None` once closed.
struct Console(Mutex<Option<HPCON>>);

impl Console {
    /// Ends the output pipe and every program still attached. May block until
    /// the output is read, so it is only called off the async thread.
    fn close(&self) {
        let console = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(console) = console {
            // SAFETY: taken out of the option, so it is closed exactly once.
            unsafe { ClosePseudoConsole(console) };
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.close();
    }
}

impl PtySession {
    /// Spawn a shell in a new pseudo-console. The arguments are those of the
    /// Unix version; there is no uid or gid to switch to, so asking for one fails.
    pub fn spawn(
        shell: &str,
        shell_args: &[String],
        cwd: &str,
        term_type: &str,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> io::Result<Self> {
        if uid.is_some() || gid.is_some() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "uid and gid are not supported on Windows"));
        }
        let (console_input, mut input_pipe) = io::pipe()?;
        let (mut output_pipe, console_output) = io::pipe()?;
        let mut handle: HPCON = 0;
        // SAFETY: both pipe ends are open. ConPTY duplicates them, so they can be dropped below.
        let result = unsafe {
            CreatePseudoConsole(
                DEFAULT_SIZE,
                console_input.as_raw_handle(),
                console_output.as_raw_handle(),
                0,
                &mut handle,
            )
        };
        if result != S_OK {
            return Err(io::Error::from_raw_os_error(result));
        }
        let console = Arc::new(Console(Mutex::new(Some(handle))));

        // Runs until the pseudo-console is closed. It keeps reading after the
        // session is gone, because closing waits for the output to be read.
        let (output_tx, output_rx) = mpsc::channel::<Bytes>(QUEUE);
        std::thread::Builder::new().name("pty-read".into()).spawn(move || {
            let mut buf = vec![0u8; CHUNK];
            while let Ok(n @ 1..) = output_pipe.read(&mut buf) {
                let _ = output_tx.blocking_send(Bytes::copy_from_slice(&buf[..n]));
            }
        })?;

        let process = Arc::new(spawn_in_console(handle, shell, shell_args, cwd, term_type)?);
        // The pseudo-console has its own copies. Ours would keep the pipes open.
        drop((console_input, console_output));

        let (input_tx, mut input_rx) = mpsc::channel::<Vec<u8>>(QUEUE);
        std::thread::Builder::new().name("pty-write".into()).spawn(move || {
            while let Some(data) = input_rx.blocking_recv() {
                if input_pipe.write_all(&data).is_err() {
                    break;
                }
            }
        })?;

        // The output pipe doesn't end with the shell, only with the console.
        let (waited, closing) = (process.clone(), console.clone());
        std::thread::Builder::new().name("pty-wait".into()).spawn(move || {
            // SAFETY: `waited` keeps the process handle open.
            unsafe { WaitForSingleObject(waited.as_raw_handle(), INFINITE) };
            closing.close();
        })?;

        let start_dir = if cwd.is_empty() { std::env::current_dir().ok() } else { Some(PathBuf::from(cwd)) };
        Ok(Self {
            console,
            process,
            output: AsyncMutex::new(Output { chunks: output_rx, rest: Bytes::new() }),
            input: input_tx,
            start_dir,
        })
    }

    /// Read output into `buf`. Returns 0 once the shell has exited. Cancel safe.
    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut output = self.output.lock().await;
        if output.rest.is_empty() {
            match output.chunks.recv().await {
                Some(chunk) => output.rest = chunk,
                None => return Ok(0),
            }
        }
        let n = buf.len().min(output.rest.len());
        output.rest.copy_to_slice(&mut buf[..n]);
        Ok(n)
    }

    /// Queue as much of `data` as fits for the shell, once there is room.
    /// Returns the bytes taken. Cancel safe: nothing is taken unless the
    /// future completes.
    pub async fn write_some(&self, data: &[u8]) -> io::Result<usize> {
        let slot = self.input.reserve().await.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let n = data.len().min(CHUNK);
        slot.send(data[..n].to_vec());
        Ok(n)
    }

    /// The directory the shell started in. Windows doesn't tell where a shell
    /// is now: PowerShell's `cd` doesn't change its process's directory.
    pub fn cwd(&self) -> Option<PathBuf> {
        self.start_dir.clone()
    }

    /// Always true: Windows doesn't tell whether a password is being typed, and
    /// local echo must never show one, so it stays off.
    pub fn hides_input(&self) -> bool {
        true
    }

    /// Resize the pseudo-console (columns × rows).
    pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        let console = self.console.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(console) = *console else { return Ok(()) };
        let clamp = |n: u16| n.clamp(1, i16::MAX as u16) as i16;
        // SAFETY: the lock keeps the pseudo-console from being closed meanwhile.
        match unsafe { ResizePseudoConsole(console, COORD { X: clamp(cols), Y: clamp(rows) }) } {
            S_OK => Ok(()),
            error => Err(io::Error::from_raw_os_error(error)),
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // The waiting thread then closes the pseudo-console.
        // SAFETY: `process` keeps the handle open; a shell that already exited is a harmless error.
        unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
    }
}

fn spawn_in_console(
    console: HPCON,
    shell: &str,
    shell_args: &[String],
    cwd: &str,
    term_type: &str,
) -> io::Result<OwnedHandle> {
    let mut command = command_line(shell, shell_args)?;
    let program = wide(OsStr::new(shell))?;
    let cwd = if cwd.is_empty() { None } else { Some(wide(OsStr::new(cwd))?) };
    let environment = environment_block(term_type);
    let attributes = Attributes::for_console(console)?;

    // SAFETY: a plain C struct, for which all zeroes is a valid value.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    // Without this, a shell started by an hterm with redirected output would
    // write to that output instead of the pseudo-console.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    startup.lpAttributeList = attributes.list();
    // SAFETY: as above.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a NUL-terminated buffer or struct that outlives the call.
    let created = unsafe {
        CreateProcessW(
            program.as_ptr(),
            command.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            environment.as_ptr().cast(),
            cwd.as_ref().map_or(std::ptr::null(), |cwd| cwd.as_ptr()),
            &startup.StartupInfo,
            &mut info,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateProcessW succeeded, so both handles are open and ours to close.
    unsafe {
        drop(OwnedHandle::from_raw_handle(info.hThread));
        Ok(OwnedHandle::from_raw_handle(info.hProcess))
    }
}

/// The list that tells CreateProcessW which pseudo-console to attach to.
struct Attributes(Vec<usize>);

impl Attributes {
    fn for_console(console: HPCON) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: with no list, this only reports the size one needs.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        let mut buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        // SAFETY: the buffer is aligned and at least `size` bytes.
        if unsafe { InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), 1, 0, &mut size) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = Self(buffer);
        // SAFETY: the list is initialized. This attribute takes the console handle itself, not a pointer to it.
        let updated = unsafe {
            UpdateProcThreadAttribute(
                attributes.list(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console as HANDLE,
                std::mem::size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if updated == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(attributes)
    }

    fn list(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_ptr().cast_mut().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: only built by `for_console`, after the list was initialized.
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
    let wide: Vec<u16> = s.encode_wide().chain([0]).collect();
    if wide[..wide.len() - 1].contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in an argument"));
    }
    Ok(wide)
}

/// Joins the arguments the way programs split them again (`CommandLineToArgvW`).
fn command_line(shell: &str, args: &[String]) -> io::Result<Vec<u16>> {
    let mut line = format!("\"{shell}\"");
    for arg in args {
        line.push_str(" \"");
        let mut backslashes = 0;
        for c in arg.chars() {
            // Backslashes are literal, except in front of a quote.
            if c == '"' {
                line.extend(std::iter::repeat_n('\\', backslashes + 1));
            }
            backslashes = if c == '\\' { backslashes + 1 } else { 0 };
            line.push(c);
        }
        line.extend(std::iter::repeat_n('\\', backslashes));
        line.push('"');
    }
    wide(OsStr::new(&line))
}

/// This process's environment with `TERM` set: `NAME=value` strings, each
/// ending in NUL, and one more NUL after the last.
fn environment_block(term_type: &str) -> Vec<u16> {
    let inherited = std::env::vars_os().filter(|(name, _)| !name.eq_ignore_ascii_case("TERM"));
    let term = (OsString::from("TERM"), OsString::from(term_type.replace('\0', "")));
    let mut block = Vec::new();
    for (name, value) in inherited.chain([term]) {
        block.extend(name.encode_wide().chain([u16::from(b'=')]).chain(value.encode_wide()).chain([0]));
    }
    block.push(0);
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn cmd(args: &[&str]) -> PtySession {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        PtySession::spawn(&std::env::var("COMSPEC").unwrap(), &args, "", "xterm", None, None).unwrap()
    }

    /// Everything the session prints until it ends or `until` shows up.
    async fn output(session: &PtySession, until: Option<&str>) -> String {
        let (mut text, mut buf) = (String::new(), [0u8; 4096]);
        let read = async {
            while !until.is_some_and(|until| text.contains(until)) {
                match session.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => text.push_str(&String::from_utf8_lossy(&buf[..n])),
                }
            }
        };
        let finished = tokio::time::timeout(Duration::from_secs(20), read).await.is_ok();
        assert!(finished, "timed out after {text:?}");
        text
    }

    #[tokio::test]
    async fn output_ends_when_the_shell_exits() {
        let text = output(&cmd(&["/c", "echo hello-%TERM%"]), None).await;
        assert!(text.contains("hello-xterm"), "{text:?}");
    }

    #[tokio::test]
    async fn typing_reaches_the_shell() {
        let session = cmd(&["/q"]);
        session.resize(40, 120).unwrap();
        // `^` escapes the next character, so only the result reads "typed".
        let typed = b"echo ty^ped\r";
        assert_eq!(session.write_some(typed).await.unwrap(), typed.len());
        output(&session, Some("typed")).await;
        session.write_some(b"exit\r").await.unwrap();
        output(&session, None).await;
    }

    #[test]
    fn arguments_are_quoted() {
        let line = command_line(r"C:\a b\sh.exe", &["x y".into(), r#"say "hi\""#.into(), r"end\".into()]).unwrap();
        let line = String::from_utf16(&line).unwrap();
        assert_eq!(line, "\"C:\\a b\\sh.exe\" \"x y\" \"say \\\"hi\\\\\\\"\" \"end\\\\\"\0");
    }
}
