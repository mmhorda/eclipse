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
    /// the secret is being echoed. Held, not read: dropping it is what restores the terminal.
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

/// Whether a guard has armed the shared slot above. One secret is prompted at a time.
#[cfg(unix)]
static ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Put the terminal's echo back, then die of the signal that was sent (`#1062`).
#[cfg(unix)]
extern "C" fn restore_then_reraise(sig: libc::c_int) {
    // SAFETY: every call below is async-signal-safe — `tcsetattr`, `signal` and `raise` are on
    // POSIX's list — and the slot was filled before this handler was installed.
    unsafe {
        if ARMED.load(std::sync::atomic::Ordering::SeqCst) {
            let saved = *(*SAVED.0.get()).as_ptr();
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &saved);
        }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

#[cfg(unix)]
impl Quiet {
    fn arm() -> Option<Self> {
        // SAFETY: `tcgetattr` is called with a correctly sized `termios`, the value it fills is
        // kept in the guard, and `Drop` restores it.
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut term) != 0 {
                return None;
            }
            let saved = term;
            term.c_lflag &= !libc::ECHO;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &term) != 0 {
                return None;
            }
            // The terminal is quiet from here, so every way out of the read has to put it back:
            // `Drop` for the ordinary ones, these handlers for Ctrl-C, a killed process and a
            // closed window. The slot is filled first, so a handler that runs the instant it is
            // installed already has the attributes to restore.
            *SAVED.0.get() = std::mem::MaybeUninit::new(saved);
            ARMED.store(true, std::sync::atomic::Ordering::SeqCst);
            let mut handlers = Vec::new();
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                let previous =
                    libc::signal(sig, restore_then_reraise as *const () as libc::sighandler_t);
                if previous != libc::SIG_ERR {
                    handlers.push((sig, previous));
                }
            }
            Some(Self { saved, handlers })
        }
    }
}

#[cfg(unix)]
impl Drop for Quiet {
    fn drop(&mut self) {
        // SAFETY: restoring the exact attributes that were read a moment ago, and the handlers
        // this guard replaced. `ARMED` goes false first, so nothing reads the slot afterwards.
        unsafe {
            ARMED.store(false, std::sync::atomic::Ordering::SeqCst);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.saved);
            for (sig, previous) in self.handlers.drain(..) {
                libc::signal(sig, previous);
            }
        }
    }
}
