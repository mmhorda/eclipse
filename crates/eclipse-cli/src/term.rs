//! A terminal secret typed with echo off, and turned back on however the guard ends (`#1062`).
//!
//! Two callers: `eclipse setup` for an API key and the Ollama Cloud token, and `eclipse web
//! passwd` for the dashboard's password. `libc` rather than a crate — the workspace has no
//! password-prompt dependency that resolves offline, and this is the whole of it. Only `ECHO` is
//! cleared: `ICANON` and `ISIG` stay on, so the read still ends at Enter and `Ctrl-C` still
//! interrupts the process.
//!
//! A dropping guard is not enough on its own. `Ctrl-C` at a secret prompt kills the process
//! without unwinding, and a terminal left with echo off types invisibly into the shell that
//! inherits it — a failure that looks like a broken machine rather than a command that went
//! wrong. So the guard also replaces the handler of every signal that ends a foreground process:
//! it restores the attributes it saved and re-raises, so the process still dies of the signal it
//! was sent.

/// Turns the terminal's echo off for as long as it lives, and back on when it drops.
pub struct EchoOff {
    /// `None` when there is no terminal to quiet — stdin is a pipe (`printf 'key\n' | eclipse
    /// setup`) or the call never got as far as `tcgetattr`. Both mean the guard is inert, not that
    /// the secret is being echoed. A terminal that *was* found and would not go quiet is the third
    /// case (`#2208`): the guard is inert there too, so `new()` says so on stderr rather than
    /// leaving the prompt silent. Held, not read: dropping it is what restores the terminal.
    #[cfg(unix)]
    _quiet: Option<Quiet>,
}

impl EchoOff {
    pub fn new() -> Self {
        #[cfg(unix)]
        {
            Self {
                _quiet: Quiet::arm(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }
}

/// The attributes this guard saved, and the signal dispositions it replaced.
#[cfg(unix)]
struct Quiet {
    saved: libc::termios,
    /// What each signal's handler was before this guard armed its own, so `Drop` can put it back.
    handlers: Vec<(libc::c_int, libc::sighandler_t)>,
    /// `#1088`: false for a second guard over a terminal that is already quiet. It restored nothing
    /// on the way in, so it must restore nothing on the way out — the attributes it would write are
    /// the quiet ones it read.
    owner: bool,
}

/// The attributes the handler restores from.
///
/// A lock cannot be taken in a signal handler, so this is a slot written before the handler is
/// armed and read only by it: no other code touches it while the guard lives.
#[cfg(unix)]
struct Slot(std::cell::UnsafeCell<std::mem::MaybeUninit<libc::termios>>);

// SAFETY: the slot is written by the thread that arms the guard, before the handler can run, and
// read by the handler only while armed. Nothing else reads or writes it.
#[cfg(unix)]
unsafe impl Sync for Slot {}

#[cfg(unix)]
static SAVED: Slot = Slot(std::cell::UnsafeCell::new(std::mem::MaybeUninit::uninit()));

/// The quiet attributes, so a resume can put the mute back (`#3063`). Written before the mute takes
/// and read only by the `SIGCONT` handler.
#[cfg(unix)]
static MUTED: Slot = Slot(std::cell::UnsafeCell::new(std::mem::MaybeUninit::uninit()));

/// Whether a guard has armed the shared slot above. One secret is prompted at a time.
#[cfg(unix)]
static ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The descriptor the guard quieted, for the handlers below (`#3063`): `StartupQuiet` can be handed
/// a terminal of its own instead of stdin, and the handlers used to write stdin's attributes back
/// whatever the guard had touched.
#[cfg(unix)]
static QUIET_FD: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(libc::STDIN_FILENO);

/// Put the terminal's echo back, then die of the signal that was sent (`#1062`).
#[cfg(unix)]
extern "C" fn restore_then_reraise(sig: libc::c_int) {
    // SAFETY: every call below is async-signal-safe — `tcsetattr`, `signal` and `raise` are on
    // POSIX's list — and the slot was filled before this handler was installed.
    unsafe {
        if ARMED.load(std::sync::atomic::Ordering::SeqCst) {
            let saved = *(*SAVED.0.get()).as_ptr();
            let fd = QUIET_FD.load(std::sync::atomic::Ordering::SeqCst);
            libc::tcsetattr(fd, libc::TCSAFLUSH, &saved);
        }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// Put the terminal's echo back, then stop — `Ctrl-Z` at a prompt that was hiding what was typed
/// (`#3063`).
///
/// A stopped job hands the terminal straight back to the shell, and the shell is about to echo what
/// is typed at *it*. The muted attributes stayed on the tty, so the shell echoed nothing — and for
/// `StartupQuiet` also read without `ICANON` and mapped no `CR` — until the job was resumed. The
/// same restore-then-reraise shape, with the stop the signal's own default action.
#[cfg(unix)]
extern "C" fn restore_then_stop(sig: libc::c_int) {
    // SAFETY: as above — `tcsetattr`, `signal` and `raise` are all async-signal-safe, and both
    // slots were filled before this handler was armed.
    unsafe {
        if ARMED.load(std::sync::atomic::Ordering::SeqCst) {
            let saved = *(*SAVED.0.get()).as_ptr();
            let fd = QUIET_FD.load(std::sync::atomic::Ordering::SeqCst);
            libc::tcsetattr(fd, libc::TCSANOW, &saved);
        }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// Put the mute back when the stopped job resumes (`#3063`).
///
/// `restore_then_stop` left `SIGTSTP` at `SIG_DFL` on its way out, so the second `Ctrl-Z` would
/// stop the job with the terminal unquieted. Re-armed here, before the mute is written.
#[cfg(unix)]
extern "C" fn mute_again_on_continue(_: libc::c_int) {
    // SAFETY: `signal` and `tcsetattr` are async-signal-safe, and `MUTED` was filled before the
    // handler was armed.
    unsafe {
        if ARMED.load(std::sync::atomic::Ordering::SeqCst) {
            libc::signal(
                libc::SIGTSTP,
                restore_then_stop as *const () as libc::sighandler_t,
            );
            let muted = *(*MUTED.0.get()).as_ptr();
            let fd = QUIET_FD.load(std::sync::atomic::Ordering::SeqCst);
            libc::tcsetattr(fd, libc::TCSANOW, &muted);
        }
    }
}

/// Install the handlers that give the terminal back on every way out of a quiet read (`#1062`,
/// `#3063`), and return what each replaced so `Drop` can put it back.
///
/// The three that end the process restore and re-raise; `SIGTSTP` restores and stops; `SIGCONT`
/// puts the mute back when the job resumes. Written once because both guards arm exactly this set
/// and a signal missed from one of the two lists is the bug this module exists to prevent.
#[cfg(unix)]
fn arm_restore_handlers() -> Vec<(libc::c_int, libc::sighandler_t)> {
    let reraise = restore_then_reraise as *const () as libc::sighandler_t;
    let stop = restore_then_stop as *const () as libc::sighandler_t;
    let resume = mute_again_on_continue as *const () as libc::sighandler_t;
    let mut handlers = Vec::new();
    for (sig, handler) in [
        (libc::SIGINT, reraise),
        (libc::SIGTERM, reraise),
        (libc::SIGHUP, reraise),
        (libc::SIGTSTP, stop),
        (libc::SIGCONT, resume),
    ] {
        // SAFETY: each handler is an `extern "C"` fn that only calls async-signal-safe functions.
        let previous = unsafe { libc::signal(sig, handler) };
        if previous != libc::SIG_ERR {
            handlers.push((sig, previous));
        }
    }
    handlers
}

#[cfg(unix)]
impl Quiet {
    fn arm() -> Option<Self> {
        // SAFETY: `tcgetattr` is called with a correctly sized `termios`, the value it fills is
        // kept in the guard, and `Drop` restores it.
        unsafe {
            // `#1088`: a second guard — `ask_secret` and `prompt_quiet` can both run in one process
            // — must not read back the attributes the first one quieted, or the drop that restored
            // them would leave the shell echoing nothing for good.
            if ARMED.load(std::sync::atomic::Ordering::SeqCst) {
                return Some(Self {
                    saved: std::mem::zeroed(),
                    handlers: Vec::new(),
                    owner: false,
                });
            }
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut term) != 0 {
                return None;
            }
            let saved = term;
            // `#3063`: the quiet attributes are computed before the handlers are armed — the
            // `SIGCONT` handler writes them back, so they have to be there before it can run —
            // but they are only written to the terminal after, for the reason below.
            let mut muted = term;
            muted.c_lflag &= !libc::ECHO;
            // `#1088`: the slots and the handlers come first and the mute second. Muting first left
            // a window where a signal arrived with the default disposition in place and the
            // terminal already quiet — the one failure this module exists to prevent.
            *SAVED.0.get() = std::mem::MaybeUninit::new(saved);
            *MUTED.0.get() = std::mem::MaybeUninit::new(muted);
            QUIET_FD.store(libc::STDIN_FILENO, std::sync::atomic::Ordering::SeqCst);
            ARMED.store(true, std::sync::atomic::Ordering::SeqCst);
            let mut handlers = arm_restore_handlers();
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &muted) != 0 {
                // Nothing was quieted, so there is nothing to restore: put the handlers back and
                // stay inert rather than leaving a handler armed for a guard that never existed.
                //
                // `#2208`: `tcgetattr` said there is a terminal here, so a mute that did not take
                // means the secret is about to be typed in the clear. Inert and silent is the one
                // answer this must not give — the caller reads on believing echo is off.
                let refused = std::io::Error::last_os_error();
                for (sig, previous) in handlers.drain(..) {
                    libc::signal(sig, previous);
                }
                ARMED.store(false, std::sync::atomic::Ordering::SeqCst);
                let _ = warn_echo_left_on(&mut std::io::stderr(), &refused);
                return None;
            }
            // The terminal is quiet from here, so every way out of the read has to put it back:
            // `Drop` for the ordinary ones, the handlers above for Ctrl-C, a killed process and a
            // closed window.
            Some(Self {
                saved,
                handlers,
                owner: true,
            })
        }
    }
}

#[cfg(unix)]
impl Drop for Quiet {
    fn drop(&mut self) {
        // SAFETY: restoring the exact attributes that were read a moment ago, and the handlers
        // this guard replaced. `#1088`: the attributes go back first and the slot is disarmed
        // second, so a signal in either window finds a termios that echoes — either already
        // restored, or still armed with the real attributes to restore.
        if !self.owner {
            return;
        }
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.saved);
            ARMED.store(false, std::sync::atomic::Ordering::SeqCst);
            for (sig, previous) in self.handlers.drain(..) {
                libc::signal(sig, previous);
            }
        }
    }
}

/// Echo and line editing off for the startup window, before the interface owns the terminal
/// (`#2901`).
///
/// The pane is printed before the MCP servers start (`#1251`), so there is a moment — with a slow
/// server, seconds — during which this process is still an ordinary program. The tty echoes what is
/// typed in that window onto the banner, and sits on it in canonical mode until `Enter`; the line
/// is handed over all at once with its `\n` still attached. By the time the interface reads it raw
/// mode is on, and crossterm reads that `\n` as `Ctrl+J` (`#371`), so the `Enter` that was meant to
/// submit became a letter in the composer: the prompt stayed typed and unsent, and its echo was
/// left stranded above the banner for good.
///
/// Only `ECHO` and `ICANON` go. `OPOST` stays on, because the banner and the `starting mcp …` lines
/// are written with plain `\n` and would staircase without it; `ISIG` stays on, so Ctrl-C still
/// ends the process. The guard arms the same restore-and-reraise handlers [`EchoOff`] arms, for the
/// reason that module doc records, and restores with `TCSANOW` rather than `TCSAFLUSH`: the
/// keystrokes typed at the banner are the ones this guard exists to keep.
pub struct StartupQuiet {
    #[cfg(unix)]
    fd: libc::c_int,
    #[cfg(unix)]
    saved: Option<libc::termios>,
    #[cfg(unix)]
    handlers: Vec<(libc::c_int, libc::sighandler_t)>,
}

impl StartupQuiet {
    /// Quiet the terminal, or stay inert when stdin is not a terminal.
    pub fn new() -> Self {
        #[cfg(unix)]
        {
            Self::on(libc::STDIN_FILENO)
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    /// [`new`](Self::new) against one descriptor, so a test can hand it a terminal of its own
    /// instead of asking what `cargo test` happened to be given on stdin.
    #[cfg(unix)]
    fn on(fd: libc::c_int) -> Self {
        // SAFETY: `tcgetattr` fills a correctly sized `termios`, the value is kept in the guard,
        // and `Drop` writes it back to this same descriptor. Every `signal` call hands over a
        // handler that only reads the slot filled below.
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut term) != 0 {
                return Self {
                    fd,
                    saved: None,
                    handlers: Vec::new(),
                };
            }
            let saved = term;
            // `#3063`: what the mute will be, computed before the handlers that can write it back.
            let mut muted = term;
            muted.c_lflag &= !(libc::ECHO | libc::ICANON);
            // `#2901`: `ICRNL` too. Left on, the tty hands the interface a `\n` for the Enter
            // key, and crossterm reads a `\n` while raw mode is on as `Ctrl+J` (`#371`) — the
            // submit becomes a letter in the composer, which is the second half of this bug.
            // Cleared here, Enter arrives as `\r` and survives the handover as Enter.
            muted.c_iflag &= !libc::ICRNL;
            // The slots and the handlers first and the mute second, for the reason `Quiet::arm`
            // records: a signal in the other order finds a quiet terminal with the default
            // disposition.
            *SAVED.0.get() = std::mem::MaybeUninit::new(saved);
            *MUTED.0.get() = std::mem::MaybeUninit::new(muted);
            QUIET_FD.store(fd, std::sync::atomic::Ordering::SeqCst);
            ARMED.store(true, std::sync::atomic::Ordering::SeqCst);
            let mut handlers = arm_restore_handlers();
            if libc::tcsetattr(fd, libc::TCSANOW, &muted) != 0 {
                for (sig, previous) in handlers.drain(..) {
                    libc::signal(sig, previous);
                }
                ARMED.store(false, std::sync::atomic::Ordering::SeqCst);
                return Self {
                    fd,
                    saved: None,
                    handlers: Vec::new(),
                };
            }
            Self {
                fd,
                saved: Some(saved),
                handlers,
            }
        }
    }

    /// Whether the terminal really was quieted — a test's question, and the only caller: a guard
    /// that could not quiet its descriptor (a pipe) is inert rather than an error.
    #[cfg(test)]
    pub fn armed(&self) -> bool {
        #[cfg(unix)]
        {
            self.saved.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

impl Default for StartupQuiet {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
impl Drop for StartupQuiet {
    fn drop(&mut self) {
        // SAFETY: the attributes written back are the ones read in `new`, and the handlers put back
        // are the ones this guard replaced. Disarmed last, so a signal in either window still finds
        // a slot holding the real attributes.
        if let Some(saved) = self.saved.take() {
            unsafe {
                // `TCSANOW`, not `TCSAFLUSH`: anything typed between the last frame and here is
                // the reader's, and flushing it is how a keystroke goes missing on the way out.
                libc::tcsetattr(self.fd, libc::TCSANOW, &saved);
                ARMED.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        for (sig, previous) in self.handlers.drain(..) {
            // SAFETY: `previous` is a disposition `signal` returned for this same signal.
            unsafe {
                libc::signal(sig, previous);
            }
        }
    }
}

/// `#2208`: the line a terminal that was found and would not go quiet is told.
///
/// Written to a handed-in stream so the sentence is a fact a test can hold: the state itself —
/// `tcgetattr` succeeding and `tcsetattr` then failing — is a TTY whose process group is in the
/// background (`SIGTTOU`), which nothing in this crate can stage. What matters is that the answer
/// is not silence, because the caller reads the secret believing echo is off.
#[cfg(unix)]
fn warn_echo_left_on(
    out: &mut dyn std::io::Write,
    refused: &std::io::Error,
) -> std::io::Result<()> {
    writeln!(
        out,
        "warning: could not turn terminal echo off ({refused}), so the secret typed here is \
         visible: continue only if nobody can see this screen"
    )
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::IsTerminal as _;

    /// The two ends of a fresh pty, for a test that needs a terminal it did not inherit.
    fn pty() -> (libc::c_int, libc::c_int) {
        let mut master = -1;
        let mut slave = -1;
        // SAFETY: `openpty` writes the two descriptors and reads nothing this process owns.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(
            rc,
            0,
            "could not open a pty: {}",
            std::io::Error::last_os_error()
        );
        (master, slave)
    }

    #[test]
    fn a_terminal_that_will_not_go_quiet_says_the_secret_is_visible() {
        let mut said = Vec::new();
        super::warn_echo_left_on(&mut said, &std::io::Error::from_raw_os_error(libc::EIO)).unwrap();
        let said = String::from_utf8(said).unwrap();
        assert!(said.contains("could not turn terminal echo off"), "{said}");
        assert!(said.contains("visible"), "{said}");
    }

    /// `#2901`: the startup guard quiets a terminal — echo and line editing off, `ICRNL` off with
    /// them — and gives back exactly what it found on the way out.
    ///
    /// A pty of its own, never the ambient stdin: `cargo test` runs with a pty when it is started
    /// from one and with a pipe otherwise, and a test that asserted about which would pass here and
    /// fail on a runner. The descriptor is handed in explicitly, so the same code runs either way.
    #[test]
    fn the_startup_guard_quiets_a_terminal_and_restores_it() {
        let (master, slave) = pty();
        // SAFETY: `termios` for a descriptor this process just opened.
        let before = unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            assert_eq!(
                libc::tcgetattr(slave, &mut term),
                0,
                "a fresh pty has attributes"
            );
            // The terminal a fresh pty describes echoes and line-edits, which is the state the
            // banner is typed into.
            assert_ne!(term.c_lflag & libc::ECHO, 0, "a fresh pty echoes");
            assert_ne!(term.c_lflag & libc::ICANON, 0, "a fresh pty is canonical");
            term
        };

        {
            let guard = super::StartupQuiet::on(slave);
            assert!(guard.armed(), "the guard quieted a real terminal");
            // SAFETY: reading the attributes the guard just wrote.
            let during = unsafe {
                let mut term: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(slave, &mut term), 0);
                term
            };
            assert_eq!(during.c_lflag & libc::ECHO, 0, "echo was left on");
            assert_eq!(during.c_lflag & libc::ICANON, 0, "line editing was left on");
            assert_eq!(
                during.c_iflag & libc::ICRNL,
                0,
                "`ICRNL` was left on, so Enter still arrives as `\\n` and reads as `Ctrl+J`"
            );
            // `OPOST` stays: the banner is written with plain `\\n` and would staircase without it.
            assert_ne!(during.c_oflag & libc::OPOST, 0, "`OPOST` was turned off");
        }

        // SAFETY: reading back what `Drop` restored.
        let after = unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave, &mut term), 0);
            term
        };
        assert_eq!(
            (after.c_lflag, after.c_iflag),
            (before.c_lflag, before.c_iflag),
            "the guard did not put back what it found"
        );

        // SAFETY: both ends belong to this test and nothing else holds them.
        unsafe {
            libc::close(slave);
            libc::close(master);
        }
    }

    /// `#2901`: a descriptor that is not a terminal is left alone, and dropping the guard is safe —
    /// `/dev/null` is the shape `eclipse ... < /dev/null` and a cron run both have.
    #[test]
    fn the_startup_guard_is_inert_when_its_descriptor_is_not_a_terminal() {
        let pipe = std::fs::File::open("/dev/null").expect("/dev/null opens");
        assert!(!pipe.is_terminal(), "/dev/null is not a terminal");
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&pipe);
        let guard = super::StartupQuiet::on(fd);
        assert!(
            !guard.armed(),
            "nothing was quieted, so nothing may be restored on the way out"
        );
        drop(guard);
        // And a second guard over the same non-terminal is harmless too.
        let second = super::StartupQuiet::on(fd);
        assert!(!second.armed());
    }
}
