//! `#813`: the dashboard's terminal — one socket, one pty, one shell.
//!
//! Every other live surface in this tree is SSE. This one is not, on purpose: a keystroke is not an
//! event. An SSE design would need a `POST` per key, which is a round-trip per letter, and the
//! output stream would still be the same connection the letters should have gone out on. So this is
//! axum's `ws` feature, the tree's first socket, and this module is the only thing that uses it.
//!
//! The shape is Hermes': bytes to and from a real pty running `$SHELL` with the workspace as its
//! `cwd`, resizes as their own JSON frame, and none of the things that were deliberately left out —
//! no ring buffer, no scrollback replay after a reload, no second tab sharing a shell, no WebGL
//! renderer, no ConPTY.
//!
//! The pty is the risky part, and all of it is `unsafe` libc: four syscalls, no cleverness. Anything
//! more belongs in a later issue.

use std::borrow::Cow;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;

use crate::app::{authority_of, is_logged_in, is_loopback_host, Shared};

/// The path the page opens. One constant, because the router, the login gate's allowlist and the
/// tests all have to agree on it.
pub const PATH: &str = "/api/ws/terminal";

/// The pty's first size, before the page's `fit` addon reports the real one. 80x24 is the terminal
/// every program is written against, so nothing draws a wrong first frame and corrects it.
const FIRST_SIZE: (u16, u16) = (80, 24);

/// What the pane shows, one sentence per gate. A close frame's reason is capped at 123 bytes and the
/// page writes `[code] reason` into the terminal as one dim line, so each of these is written to be
/// read on its own, without the code beside it.
const SIGNED_OUT: &str = "the dashboard's sign-in is gone — sign in and open the terminal again";
const FOREIGN: &str =
    "this page is not the dashboard — the terminal only opens from its own origin";
const OFF: &str = "the terminal is off: set `web.terminal = true` in your config";
const BUSY: &str = "another tab is already using this terminal";

/// `GET /api/ws/terminal` — the terminal, behind four gates.
pub async fn upgrade(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(st): State<Shared>,
) -> Response {
    // The gates are decided inside the upgraded task rather than before it: axum only lets a
    // handler choose a close code *after* the upgrade, and a code plus a sentence is the only
    // refusal the pane can draw — an HTTP 403 during the handshake leaves it blank and silent.
    // Each gate therefore accepts the socket and closes it at once.
    ws.on_upgrade(move |socket| run(socket, st, headers))
}

async fn run(mut socket: WebSocket, st: Shared, headers: HeaderMap) {
    // The order is the point: a refusal must not leave a process behind, so nothing is spawned —
    // and the slot is not even claimed — until every gate has passed.
    if !is_logged_in(&st, &headers) {
        return refuse(socket, 4401, SIGNED_OUT).await;
    }
    if !same_origin(&headers) {
        return refuse(socket, 4403, FOREIGN).await;
    }
    if !st.terminal.enabled {
        return refuse(socket, 4404, OFF).await;
    }
    if !st.terminal.claim() {
        return refuse(socket, 4409, BUSY).await;
    }
    // From here the terminal is ours, and this guard is what gives it back on every exit path —
    // the shell exiting, the tab closing, a write failing, or a panic.
    let mut hold = Hold {
        st: Arc::clone(&st),
        pid: None,
    };

    let mut pty = match Pty::open(st.terminal.cwd()) {
        Ok(pty) => pty,
        Err(why) => {
            return refuse(socket, 1011, &format!("the pty could not be opened: {why}")).await;
        }
    };
    hold.pid = Some(pty.pid);
    st.terminal.set_pid(pty.pid);

    // Pty → socket. A blocking thread, because a pty read is a syscall that blocks on the shell and
    // `AsyncFd` would mean tokio's `net` feature for one fd. The channel is the handover point: when
    // the reader ends, the sender drops, and `recv` says `None` — which is the shell having exited.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let reading = Arc::clone(&pty.master);
    std::thread::spawn(move || {
        let fd = reading.as_raw_fd();
        let mut buf = vec![0u8; 8192];
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                if tx.blocking_send(buf[..n as usize].to_vec()).is_err() {
                    break;
                }
            } else if n == 0 {
                break;
            } else {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                // `EIO` is not a failure: it is how a pty master says the child is gone.
                break;
            }
        }
    });

    loop {
        tokio::select! {
            chunk = rx.recv() => {
                let Some(bytes) = chunk else {
                    // The shell exited; the socket says so with a clean close below.
                    break;
                };
                if socket.send(Message::Binary(bytes)).await.is_err() {
                    break;
                }
            }
            frame = socket.recv() => {
                match frame {
                    None | Some(Err(_)) => break,
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(Message::Text(text))) => match classify(&text) {
                        Frame::Resize(cols, rows) => resize(&pty.master, cols, rows),
                        Frame::Ignored => {}
                        Frame::Keys(bytes) => {
                            if !write_to(Arc::clone(&pty.master), bytes).await {
                                break;
                            }
                        }
                    },
                    Some(Ok(Message::Binary(bytes))) => {
                        if !write_to(Arc::clone(&pty.master), bytes).await {
                            break;
                        }
                    }
                    // Ping and Pong are the protocol's own and axum answers the ones it must.
                    Some(Ok(_)) => {}
                }
            }
        }
    }

    // Kill the shell before giving the slot back: a reopen a millisecond later must get a fresh
    // shell, not `4409` while the old one is still dying.
    hold.stop(&mut pty).await;
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 1000,
            reason: Cow::Borrowed(""),
        })))
        .await;
}

/// Refuse an established socket with a code and a sentence.
///
/// The reason is cut to what a close frame can carry (123 bytes) rather than sent oversized: a
/// failed send would leave the pane with no message at all, which is the one outcome these
/// sentences exist to prevent.
async fn refuse(mut socket: WebSocket, code: u16, why: &str) {
    let mut reason = why.to_string();
    while reason.len() > 120 {
        reason.pop();
    }
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: Cow::Owned(reason),
        })))
        .await;
}

/// The claim on the terminal, and the promise that it is given back.
///
/// Every path out of `run` drops this, so the slot cannot be leaked by an early return, a panic in
/// a write, or a shell that outlived its socket.
struct Hold {
    st: Shared,
    pid: Option<u32>,
}

impl Hold {
    /// Kill the shell and everything it started, then reap it — and forget it, so the drop below
    /// has nothing left to do but release the slot.
    async fn stop(&mut self, pty: &mut Pty) {
        stop(&mut pty.child, pty.pid).await;
        self.pid = None;
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            // `setsid` in `pre_exec` gave the shell its own process group, so one negative pid
            // reaches the shell and every process it started. SIGKILL because this path is only
            // reached when something went wrong and waiting is not an option.
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        }
        self.st.terminal.release();
    }
}

/// The pty a terminal runs on: `openpty`, a session of its own, and the shell attached to it.
struct Pty {
    master: Arc<OwnedFd>,
    child: tokio::process::Child,
    pid: u32,
}

impl Pty {
    /// A pty of `FIRST_SIZE` with `$SHELL` running on it in `workspace`.
    ///
    /// The slave side is handed to the child's three standard streams and closed in this process the
    /// moment `spawn` returns. That is not tidiness: while the parent still holds a slave fd open,
    /// the master never reports the child as gone, and the pane would sit on a dead prompt forever.
    fn open(workspace: PathBuf) -> std::io::Result<Self> {
        let (cols, rows) = FIRST_SIZE;
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (mut master, mut slave) = (0, 0);
        // SAFETY: both out-parameters point at live stack integers, and the two nulls are the
        // "no name" and "no termios" arguments `openpty` accepts.
        if unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `openpty` has just given us two fds we own and nothing else holds.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };

        let mut cmd = tokio::process::Command::new(shell());
        cmd.current_dir(workspace)
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave))
            .kill_on_drop(true);
        // SAFETY: `pre_exec` runs between fork and exec in the child, where only async-signal-safe
        // calls belong. `setsid` and `ioctl` are both on that list.
        unsafe {
            cmd.pre_exec(|| {
                // One session and process group of the shell's own: `kill(-pid)` then reaches
                // everything it started, and a closed tab cannot leave a shell behind.
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The pty becomes this session's controlling terminal, which is what makes the
                // shell interactive and what a ^C goes to. stdin is the slave by now.
                if libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| std::io::Error::other("the shell has no pid"))?;
        Ok(Self {
            master: Arc::new(master),
            child,
            pid,
        })
    }
}

/// Kill the shell and everything in its process group, then reap it.
///
/// SIGTERM first, because a shell with a `less` open should get the chance to close it; SIGKILL
/// after half a second, because a socket that has gone must not hold a process open.
async fn stop(child: &mut tokio::process::Child, pid: u32) {
    // SAFETY: a pid and a signal. `-pid` is the process group `setsid` created; ESRCH (already
    // gone) is the ordinary case on the second half of this function and needs no handling.
    unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while tokio::time::Instant::now() < deadline {
        match child.try_wait() {
            Ok(None) => tokio::time::sleep(Duration::from_millis(10)).await,
            _ => break,
        }
    }
    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    let _ = child.wait().await;
}

/// What a text frame is: control, or the reader's keystrokes.
///
/// The two never mix. Keystrokes are whatever the terminal's `onData` produced; the page's own
/// control frames are JSON objects, which no one types, so the shape is the discriminator.
enum Frame {
    /// `{"resize":[cols, rows]}` — the pty's window, applied at once.
    Resize(u16, u16),
    /// A control frame this build will not carry out, because the size is outside the bounds it
    /// accepts. Dropped rather than typed: only a client bug produces one.
    Ignored,
    /// Everything else, byte for byte, to the shell.
    Keys(Vec<u8>),
}

#[derive(serde::Deserialize)]
struct Control {
    resize: Option<(u16, u16)>,
}

fn classify(text: &str) -> Frame {
    if text.starts_with('{') {
        if let Ok(Control {
            resize: Some((cols, rows)),
        }) = serde_json::from_str::<Control>(text)
        {
            // A size a real window can have. The page's `fit` addon reports its own measurements,
            // so anything outside this is a mistake or a probe, not a window.
            if (1..=2000).contains(&cols) && (1..=1000).contains(&rows) {
                return Frame::Resize(cols, rows);
            }
            return Frame::Ignored;
        }
    }
    Frame::Keys(text.as_bytes().to_vec())
}

/// Set the pty's window size, so `stty size` and everything that draws to the width are true.
fn resize(master: &OwnedFd, cols: u16, rows: u16) {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `TIOCSWINSZ` takes a `struct winsize` pointer, which is what `&size` is, on a pty fd
    // this process owns. A failure means the pty is gone, which the reader is about to find out.
    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
}

/// Write bytes to the pty. `false` when it is gone.
///
/// On the blocking pool, because a full pty buffer blocks — which is correct behaviour, and exactly
/// why it must not block the reactor. No buffering is added to "fix" it: a terminal that answers
/// faster than the program can paint is lying about what happened.
async fn write_to(master: Arc<OwnedFd>, bytes: Vec<u8>) -> bool {
    tokio::task::spawn_blocking(move || {
        let mut done = 0;
        while done < bytes.len() {
            let n = unsafe {
                libc::write(
                    master.as_raw_fd(),
                    bytes[done..].as_ptr().cast(),
                    bytes.len() - done,
                )
            };
            if n > 0 {
                done += n as usize;
                continue;
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
        true
    })
    .await
    .unwrap_or(false)
}

/// The reader's own shell, or a bare `sh` where there is none — a service started from a scheduler
/// has no `$SHELL` at all, and a terminal that refused to open there would be worse than one that
/// opens as `/bin/sh`.
fn shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".to_string())
}

/// Whether the request came from this dashboard's own page.
///
/// Stricter than the HTTP guard on purpose. A websocket is a state change from the first keystroke,
/// there is no CSRF token in a handshake, and every browser sends `Origin` on one — so an absent
/// `Origin` is a request that is not from a page at all, and it is refused rather than excused.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    if !is_loopback_host(host) {
        return false;
    }
    let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    authority_of(origin).eq_ignore_ascii_case(host)
}
