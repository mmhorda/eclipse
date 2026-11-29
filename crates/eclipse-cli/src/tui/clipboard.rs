//! The system clipboard.
//!
//! An application in the alternate screen has no clipboard for free: the terminal owns the
//! selection, and capture takes the selection away. OSC 52 is the protocol that asks the terminal
//! to set the clipboard anyway, and it is the only route that works over ssh — but plenty of
//! terminals are configured to refuse it, and when they do, a copy fails in silence. That silence
//! is what "mouse copy does nothing" looks like from the outside.
//!
//! So there are two routes, in this order: a clipboard tool on this machine (`wl-copy` on Wayland,
//! `xclip` or `xsel` on X11), which either works or exits non-zero and says so; and OSC 52, which
//! is the fallback and whose success cannot be observed. The caller reports which one ran rather
//! than claiming the text landed.
//!
//! The `PATH` to search is a parameter, not a global: the tests hand it a directory of stand-ins,
//! so what they exercise is this file's decision-making and never the real clipboard.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// How a copy was made, so the interface can say what actually happened.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    /// A tool on this machine, by the name it calls itself in a report.
    Tool(&'static str),
    /// OSC 52, through the terminal: sent, and unobservable from here.
    Osc52,
}

impl Method {
    pub fn describe(self) -> String {
        match self {
            Method::Tool(name) => format!("the clipboard ({name})"),
            Method::Osc52 => {
                "the terminal's clipboard (osc 52; the terminal may refuse it)".to_string()
            }
        }
    }
}

struct Tool {
    /// What a person would call it, for the note after a copy.
    name: &'static str,
    write: (&'static str, &'static [&'static str]),
    read: (&'static str, &'static [&'static str]),
}

/// Every way this program knows to reach the clipboard, in the order they are tried. Wayland
/// first: on a Wayland session `xclip` may exist and still fail, since there is no X server.
const TOOLS: &[Tool] = &[
    Tool {
        name: "wl-clipboard",
        write: ("wl-copy", &[]),
        read: ("wl-paste", &["-n"]),
    },
    Tool {
        name: "xclip",
        write: ("xclip", &["-selection", "clipboard"]),
        read: ("xclip", &["-selection", "clipboard", "-o"]),
    },
    Tool {
        name: "xsel",
        write: ("xsel", &["--clipboard", "--input"]),
        read: ("xsel", &["--clipboard", "--output"]),
    },
];

/// The `PATH` this process was started with.
pub fn path() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

/// Find `program` in `search`, the way a shell would: the first directory that holds a file of
/// that name wins.
fn find(program: &str, search: &std::ffi::OsStr) -> Option<PathBuf> {
    search
        .as_bytes()
        .split(|b| *b == b':')
        .map(|dir| {
            let mut path = PathBuf::from(std::ffi::OsStr::from_bytes(dir));
            path.push(program);
            path
        })
        .find(|candidate| candidate.is_file())
}

/// Put `text` on the clipboard, through the first tool that works.
///
/// `Err` means no tool is installed or every one of them failed; the caller then falls back to
/// [`osc52`]. A tool that is present but broken (an `xclip` on a Wayland session with no X server)
/// is a normal case, not an error worth reporting on its own — it simply is not the one that runs.
pub fn write(text: &str, search: &std::ffi::OsStr) -> Result<Method, String> {
    let mut refused = Vec::new();
    for tool in TOOLS {
        let (program, args) = tool.write;
        let Some(binary) = find(program, search) else {
            continue;
        };
        match write_via(&binary, args, text) {
            Ok(()) => return Ok(Method::Tool(tool.name)),
            Err(why) => refused.push(format!("{program}: {why}")),
        }
    }
    if refused.is_empty() {
        Err("no clipboard tool found (wl-copy, xclip or xsel)".to_string())
    } else {
        Err(refused.join("; "))
    }
}

fn write_via(binary: &std::path::Path, args: &[&str], text: &str) -> std::io::Result<()> {
    let mut child = Command::new(binary)
        .args(args)
        // A tool that waits to be a daemon (xclip holds the selection) must not inherit this
        // program's stdout: it would keep the alternate screen's file descriptor open.
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("exited with {status}")))
    }
}

/// What is on the clipboard, without the newline a tool adds to whatever it prints.
///
/// `Err` carries the reason: no tool, or every tool that exists refused. Empty is not an error —
/// an empty clipboard is a real answer, and pasting nothing is what should happen.
pub fn read(search: &std::ffi::OsStr) -> Result<String, String> {
    let mut refused = Vec::new();
    for tool in TOOLS {
        let (program, args) = tool.read;
        let Some(binary) = find(program, search) else {
            continue;
        };
        match read_via(&binary, args) {
            Ok(text) => return Ok(text),
            Err(why) => refused.push(format!("{program}: {why}")),
        }
    }
    if refused.is_empty() {
        Err("no clipboard tool found (wl-paste, xclip or xsel)".to_string())
    } else {
        Err(refused.join("; "))
    }
}

fn read_via(binary: &std::path::Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|why| why.to_string())?;
    if !out.status.success() {
        return Err(format!("exited with {}", out.status));
    }
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    // `wl-paste` without `-n`, and both X11 tools, end what they print with a newline that is not
    // part of the copied text. One line, because a pasted file keeps its own ending.
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    Ok(text)
}

/// The escape sequence that asks the terminal to set the clipboard. Returned rather than written:
/// only the caller owns stdout, and it is mid-frame here.
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

/// Base64, RFC 4648. Twenty lines beats a dependency for one escape sequence.
pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// A fixture directory for tests in this module and its siblings. Test-only: the program never
/// writes a shell script.
///
/// Under `target/`, not `/tmp`, because these are shell scripts and have to be written *and*
/// executed. Scoped per process: `cargo test` runs more than one test binary, and a wipe that one
/// process performs while another is writing into the same tree is `PermissionDenied` on a
/// directory that existed a moment ago. Directories belonging to processes that are gone are
/// cleared, so a run does not inherit the last one's debris.
#[cfg(test)]
pub(crate) fn tests_fixture(tag: &str) -> std::path::PathBuf {
    static MINE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let mine = MINE.get_or_init(|| {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures");
        std::fs::create_dir_all(&base)
            .unwrap_or_else(|why| panic!("could not create {}: {why}", base.display()));
        let me = std::process::id();
        for entry in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            if pid != me && !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let mine = base.join(me.to_string());
        let _ = std::fs::remove_dir_all(&mine);
        std::fs::create_dir_all(&mine)
            .unwrap_or_else(|why| panic!("could not create {}: {why}", mine.display()));
        mine
    });
    let dir = mine.join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)
        .unwrap_or_else(|why| panic!("could not create {}: {why}", dir.display()));
    dir
}

/// Retry a clipboard call while the kernel says the script is busy.
///
/// `ETXTBSY` is a *test-process* artefact, not a product bug: `Command::spawn` in any thread forks,
/// and a fork duplicates every descriptor the process holds open for writing — including one a
/// sibling test opened a moment ago on its stand-in script. Until that child is gone, the kernel
/// refuses to execute the inode. Writing beside the name and renaming does not help: it is the same
/// inode behind a different name. So the fixture tests wait it out, and nothing in the program does.
#[cfg(test)]
pub(crate) fn retrying<T>(mut step: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    let mut last = String::new();
    for _ in 0..100 {
        match step() {
            Err(why) if why.contains("Text file busy") => {
                last = why;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => return other,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A scratch directory inside the build tree, not in `/tmp`.
    ///
    /// A stand-in tool is a shell script, so it has to be written *and executed*, and `/tmp` is
    /// not guaranteed to allow either wherever this suite runs: one CI run failed the four
    /// fixture tests with `PermissionDenied` on the write, on the same commit that passed on a
    /// different runner. The build tree is where the compiler already writes and executes, so a
    /// fixture there inherits an environment known to work. It is also left behind on a panic,
    /// which is where somebody needs to look.
    fn fixture(tag: &str) -> std::path::PathBuf {
        super::tests_fixture(tag)
    }

    /// A directory of stand-in tools: `name` runs `body`, and is executable.
    ///
    /// Writing a path this process has already executed is `ETXTBSY` — "Text file busy" — so a
    /// test that wants a tool to behave differently gets its own fixture, not a rewrite. The
    /// assertion below says so at the point where somebody would try it.
    fn tools(dir: &std::path::Path, name: &str, body: &str) {
        let path = dir.join(name);
        assert!(
            !path.exists(),
            "{} already exists: give the test its own fixture instead of rewriting a script \
             that may have been executed (ETXTBSY)",
            path.display()
        );
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n"))
            .unwrap_or_else(|why| panic!("could not write {}: {why}", path.display()));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|why| panic!("could not chmod {}: {why}", path.display()));
    }

    #[test]
    fn a_copy_goes_through_the_tool_that_exists() {
        let dir = fixture("copy");
        // The stand-in records both the argument it was given and what came on stdin, which is
        // the whole contract: `-selection clipboard`, then the text.
        tools(
            &dir,
            "xclip",
            "printf '%s\\n' \"$*\" > \"$0.args\"; cat >> \"$0.args\"",
        );
        let found = dir.as_os_str();
        assert_eq!(
            write("héllo", found).unwrap(),
            Method::Tool("xclip"),
            "xclip is the only tool here, so it is the one that runs"
        );
        let recorded = std::fs::read_to_string(dir.join("xclip.args")).unwrap();
        assert_eq!(recorded, "-selection clipboard\nhéllo");
    }

    #[test]
    fn wayland_is_preferred_over_x11_when_both_are_installed() {
        let dir = fixture("wayland");
        tools(&dir, "wl-copy", "cat > /dev/null");
        tools(&dir, "xclip", "exit 1");
        let found = dir.as_os_str();
        assert_eq!(
            retrying(|| write("x", found)).unwrap(),
            Method::Tool("wl-clipboard")
        );
    }

    #[test]
    fn a_tool_that_fails_hands_over_to_the_next_one() {
        // An `xclip` on a Wayland session: installed, and useless. The next tool gets its chance
        // rather than the copy reporting a failure that a different tool would not have had.
        let dir = fixture("handover");
        tools(&dir, "wl-copy", "cat > /dev/null; exit 3");
        tools(&dir, "xsel", "cat > /dev/null");
        let found = dir.as_os_str();
        assert_eq!(
            retrying(|| write("x", found)).unwrap(),
            Method::Tool("xsel")
        );
    }

    #[test]
    fn no_tool_at_all_is_an_error_the_caller_can_fall_back_from() {
        let dir = fixture("nothing");
        let found = dir.as_os_str();
        let why = retrying(|| write("x", found)).unwrap_err();
        assert!(why.contains("no clipboard tool"), "{why}");
        assert!(retrying(|| read(found))
            .unwrap_err()
            .contains("no clipboard tool"));
    }

    #[test]
    fn a_read_strips_the_newline_the_tool_adds_and_keeps_the_rest() {
        let dir = fixture("read");
        tools(&dir, "wl-paste", "printf 'two\\nlines\\n'");
        assert_eq!(retrying(|| read(dir.as_os_str())).unwrap(), "two\nlines");
    }

    /// An empty clipboard is a real answer: pasting nothing is what should happen. Its own
    /// fixture, because rewriting a script this process has just executed is `ETXTBSY`.
    #[test]
    fn an_empty_clipboard_is_an_empty_string_not_an_error() {
        let dir = fixture("read-empty");
        tools(&dir, "wl-paste", "printf ''");
        assert_eq!(retrying(|| read(dir.as_os_str())).unwrap(), "");
    }

    /// The sequence is the protocol: an introducer, the selection, base64, and a terminator the
    /// terminal will accept. It is also the only part a test can pin without a terminal.
    #[test]
    fn the_sequence_is_well_formed() {
        assert_eq!(osc52("ab"), "\x1b]52;c;YWI=\x07");
        assert_eq!(osc52(""), "\x1b]52;c;\x07");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64("héllo".as_bytes()), "aMOpbGxv");
    }
}
