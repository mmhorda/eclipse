//! The tool bridge: a program the agent wrote, calling the agent's own tools.
//!
//! A script is only as useful as what it can reach. Without a bridge, a script the model writes
//! can read files and run programs, and that is all — every *decision* it would want to make
//! with a tool (search this, patch that, ask that endpoint) has to come back to the model as
//! twenty round trips, each one re-sending the conversation. With a bridge, the loop lives in the
//! script where a loop belongs, and the model sees one result.
//!
//! **The protocol is one JSON line each way over a Unix socket.** The parent listens; the child
//! gets the path in [`ENV_TOOL_SOCKET`] and sends `{"name": …, "arguments": {…}}`, and reads back
//! `{"ok": true, "output": …}` or `{"ok": false, "error": …}`. No framing beyond a newline, no
//! handshake, no version: there is one writer and one reader, and the child is the one we just
//! started. `eclipse tool <name> [json]` is the client, so a script in any language can reach the
//! bridge with `curl --unix-socket` or with four lines of anything.
//!
//! **A call through the bridge is a call.** It goes to
//! [`ToolRegistry::dispatch_scoped`], so the tool named faces `[tools] disabled`, its policy, the
//! plugin hooks, the approval prompt on its own `describe_call`, and the output cap — the same
//! funnel a call from the model goes through. The bridge is a *transport*, not a privilege: the
//! only thing it adds is that the caller is a program.
//!
//! **The wait is a `select!`, not a spawn.** The child's tool calls are answered on the same task
//! that is waiting for it, so the registry and the run scope are borrowed for the duration and
//! nothing needs an `Arc` back into the registry. The output readers are their own tasks — a
//! child that fills its stdout pipe must not stop serving its own requests.

use crate::tools::{CallScope, ToolError};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// Where the child finds the bridge. Set for every process Eclipse starts; absent means there is
/// no bridge, which is what `eclipse tool` outside a run reports.
pub const ENV_TOOL_SOCKET: &str = "ECLIPSE_TOOL_SOCKET";

/// The most one request or response may be. A tool call is a few kilobytes of JSON; a megabyte is
/// a mistaken write, and reading it unbounded is a way to be eaten by a child that loops.
const MAX_LINE_BYTES: u64 = 1024 * 1024;

/// How many bridge connections are served at once.
///
/// A script can open as many sockets as it likes — the child's cgroup bounds its processes, not its
/// connections — and every accepted one was dispatched in the parent straight away, so one
/// `execute_code` could run a hundred tool calls at once, whatever `[tools] concurrency` says and
/// whatever the child's own sandbox promised (#846). Past this many, the listener stops accepting:
/// the kernel queues the rest and they are served as slots free, which is backpressure rather than
/// a refusal the child cannot do anything about.
const MAX_IN_FLIGHT: usize = 8;

/// One request, as the child sends it.
#[derive(serde::Deserialize)]
struct Request {
    name: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

/// One answer, as the child reads it.
#[derive(serde::Serialize)]
struct Response<'a> {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

/// A listening socket for the length of one run, removed when it goes out of scope.
pub struct Bridge {
    path: PathBuf,
    listener: tokio::net::UnixListener,
    /// The directory the socket lives in, removed with it. Kept separate from `path` so a failed
    /// unlink cannot leave the directory behind as well.
    dir: PathBuf,
}

impl Bridge {
    /// Bind a socket in a fresh 0700 directory under the system temporary directory.
    ///
    /// The directory is per-run and mode 0700: the socket is only as private as the directory
    /// that holds it, and a predictable path in a shared `/tmp` would let another user connect
    /// and call tools as the agent.
    ///
    /// The path is short on purpose — a Unix socket path is capped at `SUN_LEN`, and a scripts
    /// directory under a deep config path can easily be half of that budget already.
    ///
    /// A caller that runs the child under `shell_isolate = "fs"` binds [`Self::dir`] into the
    /// namespace, because the child gets a fresh `/tmp` and would otherwise be told about a path
    /// that does not exist where it runs (#550).
    ///
    /// Must be called inside a Tokio runtime: the listener is handed to the reactor here, so that
    /// `accept` in [`Self::wait_serving`] can be one arm of a `select!`.
    pub fn bind() -> Result<Self, ToolError> {
        let base = std::env::temp_dir();
        let dir = base.join(format!("eclipse-bridge-{}-{}", std::process::id(), nonce()));
        // Mode at creation, and the failure is not swallowed (#779): `create_dir_all` + a `chmod`
        // whose error was dropped left the socket's directory at the umask's mode whenever the
        // chmod failed, and this type's promise — "the socket is only as private as the directory"
        // — was then quietly false.
        #[cfg(unix)]
        let made = {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
        };
        #[cfg(not(unix))]
        let made = std::fs::create_dir_all(&dir);
        made.map_err(|e| ToolError::Failed(format!("cannot create {}: {e}", dir.display())))?;

        // Every later failure removes it (#779): a failed bind used to leave one
        // `eclipse-bridge-<pid>-<nonce>` directory in $TMPDIR per call that could not run, because
        // `Drop` only exists on a constructed `Bridge`.
        match Self::bind_in(dir.clone()) {
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
            ok => ok,
        }
    }

    /// The socket itself, in a directory that already exists.
    fn bind_in(dir: PathBuf) -> Result<Self, ToolError> {
        let path = dir.join("tools.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path)
            .map_err(|e| ToolError::Failed(format!("cannot bind {}: {e}", path.display())))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| ToolError::Failed(format!("cannot set non-blocking: {e}")))?;
        let listener = tokio::net::UnixListener::from_std(listener)
            .map_err(|e| ToolError::Failed(format!("cannot watch {}: {e}", path.display())))?;
        Ok(Self {
            path,
            listener,
            dir,
        })
    }

    /// The path the child is told about.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The directory holding the socket: what a caller binds into an `fs` namespace (#550).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Answer one request from `conn`. Reads exactly one line, so a child that connects and says
    /// nothing is bounded by its own timeout rather than by ours.
    async fn serve(&self, conn: tokio::net::UnixStream, scope: &CallScope<'_>) {
        let (read, mut write) = conn.into_split();
        let mut line = String::new();
        let mut reader = BufReader::new(read);
        let body = match tokio::time::timeout(
            Duration::from_secs(1),
            (&mut reader).take(MAX_LINE_BYTES).read_line(&mut line),
        )
        .await
        {
            Ok(Ok(n)) if n > 0 => line,
            // A connection that says nothing is a health check or a mistake; either way there is
            // nothing to answer and no reason to hold the run open.
            _ => return,
        };
        let reply = match serde_json::from_str::<Request>(&body) {
            Err(e) => serde_json::to_string(&Response {
                ok: false,
                output: None,
                error: Some(&format!("request is not JSON: {e}")),
            })
            .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"unserialisable\"}".into()),
            Ok(req) => {
                // The same funnel as a call the model made. `call_id: None` because the ids
                // belong to model-issued calls and a hook correlating them must not match a
                // script's call to a model's.
                let raw = req.arguments.to_string();
                let outcome = scope
                    .registry
                    .dispatch_scoped(&req.name, &raw, scope.approver, None, scope.run)
                    .await;
                // `#453`: a scripted call has nowhere to pause — the parent turn is inside the
                // `script` call, so there is no boundary to stop at and no later process that can
                // resume the child. Answering "waiting for an answer" would be a lie the child can
                // never resolve, so this says what happened: the call was refused, and the route
                // that can wait is the model's own turn.
                let refused = outcome.deferred.then(|| {
                    format!(
                        "`{}` needs your approval, and a call from inside a script cannot wait for \
                         one: it was refused. Make the call from the model's turn, where it can \
                         pause, or run it yourself once you have decided.",
                        req.name
                    )
                });
                let response = if let Some(reason) = refused.as_deref() {
                    Response {
                        ok: false,
                        output: None,
                        error: Some(reason),
                    }
                } else if outcome.is_error {
                    Response {
                        ok: false,
                        output: None,
                        error: Some(outcome.output.as_str()),
                    }
                } else {
                    Response {
                        ok: true,
                        output: Some(outcome.output.as_str()),
                        error: None,
                    }
                };
                serde_json::to_string(&response)
                    .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"unserialisable\"}".into())
            }
        };
        let mut reply = reply;
        reply.push('\n');
        let _ = write.write_all(reply.as_bytes()).await;
        let _ = write.flush().await;
    }

    /// Wait for the child, answering tool calls while it runs.
    ///
    /// Connections are served concurrently: `serve` awaits the tool call to finish, and answering it
    /// inline meant a second `eclipse tool` call (or the same script calling two tools at once)
    /// waited behind the first until its own 60 s client budget ran out. The child then saw "the
    /// bridge closed the connection" for a call the server was about to run anyway.
    ///
    /// Concurrent, and bounded: `accept` is skipped while [`MAX_IN_FLIGHT`] connections are being
    /// served, so a script cannot fan out more tool calls than that at a time. Anything past it stays
    /// in the listener's backlog and is picked up as a slot frees.
    pub(crate) async fn wait_serving(
        &self,
        running: &mut crate::tools::Running,
        scope: &CallScope<'_>,
    ) -> Result<std::process::ExitStatus, ToolError> {
        type Serve<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
        let mut serving: futures_util::stream::FuturesUnordered<Serve<'_>> =
            futures_util::stream::FuturesUnordered::new();
        loop {
            tokio::select! {
                accepted = self.listener.accept(), if serving.len() < MAX_IN_FLIGHT => {
                    // A refused connection is the child's problem to report; a run must not die
                    // because one connect failed.
                    if let Ok((conn, _)) = accepted {
                        serving.push(Box::pin(self.serve(conn, scope)));
                    }
                }
                _ = futures_util::StreamExt::next(&mut serving), if !serving.is_empty() => {}
                status = running.wait() => return status,
            }
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// A nonce for the socket directory. Not cryptography: it only has to differ from another
/// Eclipse starting in the same second, and 0700 on the directory does the rest.
///
/// The clock alone was not enough (#846): two bridges bound in one clock tick — two threads, or a
/// clock too coarse to split them — produced the same directory, and the second `bind` failed with
/// `EADDRINUSE` for a run that had done nothing wrong. The counter is what differs.
fn nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Run a child with a bridge: bounded by `timeout`, killed as a group, output capped, and its tool
/// calls answered until it exits.
///
/// Same guarantees as [`crate::tools::run_to_completion`], because it starts the process the same
/// way; the difference is only in what the parent is doing while it waits.
///
/// `build` is a builder, not a built command: the start can be refused with `ETXTBSY` when another
/// thread still holds the script open, and the retry has to construct a fresh `Command`. Taking a
/// command once and `expect`ing on the second call turned that retry into a panic.
pub async fn run_with_bridge<F>(
    build: F,
    bridge: &Bridge,
    max_bytes: usize,
    timeout: Duration,
    kill_grace: Duration,
    sandbox: &crate::sandbox::Sandbox,
    scope: &CallScope<'_>,
) -> Result<String, ToolError>
where
    F: FnMut() -> tokio::process::Command,
{
    run_with_bridge_built(
        build, bridge, max_bytes, timeout, kill_grace, sandbox, scope,
    )
    .await
}

/// [`run_with_bridge`] for a child that has to be built again if starting it is refused —
/// `ETXTBSY` on a script another thread was writing, say. The bridge socket is bound once, so the
/// retry is the same bridge with a new process.
pub async fn run_with_bridge_built<F>(
    mut build: F,
    bridge: &Bridge,
    max_bytes: usize,
    timeout: Duration,
    kill_grace: Duration,
    sandbox: &crate::sandbox::Sandbox,
    scope: &CallScope<'_>,
) -> Result<String, ToolError>
where
    F: FnMut() -> tokio::process::Command,
{
    let (mut running, cgroup_unavailable) = crate::tools::start_retrying(
        || {
            let mut cmd = build();
            cmd.env(ENV_TOOL_SOCKET, bridge.path());
            cmd
        },
        max_bytes,
        sandbox,
    )
    .await?;
    let status = match tokio::time::timeout(timeout, bridge.wait_serving(&mut running, scope)).await
    {
        Ok(done) => done?,
        Err(_) => return Err(running.timed_out(timeout, kill_grace).await),
    };
    let out = running.finish(status).await;
    Ok(
        match sandbox.afterwards_note(false, cgroup_unavailable.as_deref()) {
            Some(note) => format!("{out}\n\n{note}"),
            None => out,
        },
    )
}

/// What a child reports when it asks the bridge for a tool.
#[derive(serde::Deserialize)]
struct ClientResponse {
    ok: bool,
    #[serde(default)]
    output: String,
    #[serde(default)]
    error: String,
}

/// One tool call over the bridge, from the child's side: what `eclipse tool` runs.
///
/// Returns the text to print and the exit code to leave with, because a script's `&&` chain
/// depends on it: 0 when the tool ran, 1 when it refused or failed, 2 when there is no bridge.
pub async fn call_over_bridge(name: &str, arguments: &str) -> (String, i32) {
    let Some(path) = std::env::var_os(ENV_TOOL_SOCKET) else {
        return (
            format!(
                "no tool bridge: {ENV_TOOL_SOCKET} is not set. `eclipse tool` reaches the tools of \
                 the run that started this program; outside a run there is nothing to call — use \
                 `eclipse run` and let the agent's script call it."
            ),
            2,
        );
    };
    let args: serde_json::Value = if arguments.trim().is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_str(arguments) {
            Ok(v) => v,
            Err(e) => {
                return (
                    format!(
                        "arguments are not JSON: {e}. Pass an object, e.g. '{{\"path\": \"x\"}}'"
                    ),
                    2,
                )
            }
        }
    };
    let request = serde_json::json!({"name": name, "arguments": args}).to_string();
    let stream = match tokio::net::UnixStream::connect(&path).await {
        Ok(s) => s,
        Err(e) => {
            return (
                format!(
                    "cannot reach the tool bridge at {}: {e}. The run that started this program \
                     may have finished.",
                    PathBuf::from(&path).display()
                ),
                2,
            )
        }
    };
    let (read, mut write) = stream.into_split();
    let mut request = request;
    request.push('\n');
    if let Err(e) = write.write_all(request.as_bytes()).await {
        return (format!("cannot send to the tool bridge: {e}"), 2);
    }
    let _ = write.flush().await;
    let mut line = String::new();
    let mut reader = BufReader::new(read);
    match tokio::time::timeout(
        Duration::from_secs(60),
        (&mut reader).take(MAX_LINE_BYTES).read_line(&mut line),
    )
    .await
    {
        Ok(Ok(0)) | Err(_) => (
            "the tool bridge closed the connection without answering".to_string(),
            2,
        ),
        Ok(Ok(_)) => match serde_json::from_str::<ClientResponse>(&line) {
            Ok(r) if r.ok => (r.output, 0),
            Ok(r) => (r.error, 1),
            Err(e) => (format!("the tool bridge's answer is not JSON: {e}"), 2),
        },
        Ok(Err(e)) => (format!("cannot read from the tool bridge: {e}"), 2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Policy;
    use crate::tools::{spawn, AllowAll, DenyAll, RunScope, Tool, ToolRegistry};

    struct Echo;

    #[async_trait::async_trait]
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Say back what it was given."
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"msg":{"type":"string"}}})
        }
        async fn call(&self, args: serde_json::Value) -> Result<String, ToolError> {
            Ok(format!("echo: {}", args["msg"].as_str().unwrap_or("")))
        }
    }

    /// Speak the protocol from the child's side, exactly as `eclipse tool` does.
    async fn ask(path: &Path, body: &str) -> String {
        let stream = tokio::net::UnixStream::connect(path).await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut req = body.to_string();
        req.push('\n');
        write.write_all(req.as_bytes()).await.unwrap();
        let mut line = String::new();
        BufReader::new(read).read_line(&mut line).await.unwrap();
        line
    }

    /// Start a child that lives long enough to be asked something, then serve it.
    async fn with_child(
        policy: Policy,
        approver: &dyn crate::tools::Approver,
        body: &'static str,
    ) -> String {
        let mut registry = ToolRegistry::new(4096);
        registry.register(std::sync::Arc::new(Echo), policy);
        let run = RunScope::default();
        let scope = CallScope {
            approver,
            run: &run,
            registry: &registry,
            call_id: None,
        };
        let bridge = Bridge::bind().unwrap();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("sleep 0.6");
        cmd.env(ENV_TOOL_SOCKET, bridge.path());
        let mut running = spawn(cmd, 4096, None).unwrap();
        let path = bridge.path().to_path_buf();
        let client = tokio::spawn(async move { ask(&path, body).await });
        let _ = bridge.wait_serving(&mut running, &scope).await.unwrap();
        // The child has exited; the client finished first because it was one round trip.
        client.await.unwrap()
    }

    #[tokio::test]
    async fn a_request_over_the_bridge_runs_the_named_tool_and_answers() {
        let answer = with_child(
            Policy::Allow,
            &AllowAll,
            r#"{"name":"echo","arguments":{"msg":"hi"}}"#,
        )
        .await;
        assert!(answer.contains("\"ok\":true"), "{answer}");
        assert!(answer.contains("echo: hi"), "{answer}");
    }

    #[tokio::test]
    async fn a_tool_that_asks_still_asks_when_a_program_calls_it() {
        let answer = with_child(
            Policy::Ask,
            &DenyAll,
            r#"{"name":"echo","arguments":{"msg":"hi"}}"#,
        )
        .await;
        assert!(answer.contains("\"ok\":false"), "{answer}");
        assert!(
            answer.contains("declined"),
            "the bridge is a transport, not a privilege: {answer}"
        );
    }

    /// `#453`: a deferred call reached from inside a script is refused, and it says so. The turn
    /// cannot pause there, so "waiting for an answer" would name a wait nothing will ever end.
    #[tokio::test]
    async fn a_call_that_needs_an_answer_is_refused_because_a_script_cannot_wait() {
        struct Defering;
        #[async_trait::async_trait]
        impl crate::tools::Approver for Defering {
            async fn decide(
                &self,
                _call: &crate::approvals::Pending,
            ) -> crate::approvals::Decision {
                crate::approvals::Decision::Defer
            }
        }
        let answer = with_child(
            Policy::Ask,
            &Defering,
            r#"{"name":"echo","arguments":{"msg":"hi"}}"#,
        )
        .await;
        assert!(answer.contains("\"ok\":false"), "{answer}");
        assert!(
            answer.contains("cannot wait"),
            "the refusal names the reason: {answer}"
        );
        assert!(
            !answer.contains("is not approved yet"),
            "and does not claim something is waiting: {answer}"
        );
        assert!(
            !answer.contains("echo: hi"),
            "the tool did not run: {answer}"
        );
    }

    #[tokio::test]
    async fn an_unknown_tool_is_answered_rather_than_dropped() {
        let answer = with_child(
            Policy::Allow,
            &AllowAll,
            r#"{"name":"nope","arguments":{}}"#,
        )
        .await;
        assert!(answer.contains("\"ok\":false"), "{answer}");
        assert!(answer.contains("unknown tool"), "{answer}");
    }

    #[tokio::test]
    async fn a_request_that_is_not_json_gets_an_answer_saying_so() {
        let answer = with_child(Policy::Allow, &AllowAll, "not json at all").await;
        assert!(answer.contains("not JSON"), "{answer}");
    }

    #[tokio::test]
    async fn a_socket_directory_is_private_to_the_user() {
        let bridge = Bridge::bind().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(bridge.dir.as_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o700,
                "the socket is only as private as its directory"
            );
        }
        assert!(bridge.path().exists());
        let path = bridge.path().to_path_buf();
        drop(bridge);
        assert!(!path.exists(), "the socket is removed with the run");
    }

    #[tokio::test]
    async fn a_nonce_differs_between_two_bridges_in_the_same_process() {
        let a = Bridge::bind().unwrap();
        let b = Bridge::bind().unwrap();
        assert_ne!(a.path(), b.path());
    }

    /// A tool that is slow enough to be concurrent, and that records how many calls ran at once.
    struct Slow {
        running: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Tool for Slow {
        fn name(&self) -> &str {
            "slow"
        }
        fn description(&self) -> &str {
            "Take a moment."
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        async fn call(&self, _args: serde_json::Value) -> Result<String, ToolError> {
            use std::sync::atomic::Ordering;
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            Ok("done".to_string())
        }
    }

    /// `#846`: every accepted connection was pushed into the `FuturesUnordered` and dispatched, so a
    /// script that opened a hundred sockets ran a hundred tool calls at once — past `[tools]
    /// concurrency` and past its own cgroup.
    #[tokio::test]
    async fn a_script_cannot_fan_out_more_bridge_calls_than_the_cap() {
        use std::sync::atomic::Ordering;
        let slow = std::sync::Arc::new(Slow {
            running: std::sync::atomic::AtomicUsize::new(0),
            peak: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut registry = ToolRegistry::new(4096);
        registry.register(slow.clone(), Policy::Allow);
        let run = RunScope::default();
        let scope = CallScope {
            approver: &AllowAll,
            run: &run,
            registry: &registry,
            call_id: None,
        };
        let bridge = Bridge::bind().unwrap();
        // The child lives long enough for every client to be served.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("sleep 2");
        cmd.env(ENV_TOOL_SOCKET, bridge.path());
        let mut running = spawn(cmd, 4096, None).unwrap();
        let path = bridge.path().to_path_buf();
        let mut clients = Vec::new();
        for _ in 0..(MAX_IN_FLIGHT * 2) {
            let path = path.clone();
            clients.push(tokio::spawn(async move {
                ask(&path, r#"{"name":"slow","arguments":{}}"#).await
            }));
        }
        let _ = bridge.wait_serving(&mut running, &scope).await.unwrap();
        let mut answered = 0;
        for client in clients {
            if client.await.unwrap().contains("\"ok\":true") {
                answered += 1;
            }
        }
        assert_eq!(
            answered,
            MAX_IN_FLIGHT * 2,
            "every call is answered, just not all at once"
        );
        let peak = slow.peak.load(Ordering::SeqCst);
        assert!(
            peak <= MAX_IN_FLIGHT,
            "{peak} calls ran at once; the cap is {MAX_IN_FLIGHT}"
        );
        assert!(peak > 1, "the cap is not a serialisation: {peak}");
    }
}
