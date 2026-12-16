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
            // `#1088`: the slot and the handlers come first and the mute second. Muting first left a
            // window where a signal arrived with the default disposition in place and the terminal
            // already quiet — the one failure this module exists to prevent.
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
            term.c_lflag &= !libc::ECHO;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &term) != 0 {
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
    #[test]
    fn a_terminal_that_will_not_go_quiet_says_the_secret_is_visible() {
        let mut said = Vec::new();
        super::warn_echo_left_on(&mut said, &std::io::Error::from_raw_os_error(libc::EIO)).unwrap();
        let said = String::from_utf8(said).unwrap();
        assert!(said.contains("could not turn terminal echo off"), "{said}");
        assert!(said.contains("visible"), "{said}");
    }
}
