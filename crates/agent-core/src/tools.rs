//! Tool registry, dispatch and the built-in (gated) tools.
//!
//! Every tool is registered with a [`Policy`]. `Deny` tools are not advertised to the
//! model and never run; `Ask` tools run only if the front-end's [`Approver`] agrees.

use crate::config::{Policy, ToolsConfig};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("{0}")]
    Failed(String),
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema for the arguments object.
    fn parameters(&self) -> Value;
    /// Human-readable one-liner shown when asking for approval.
    fn describe_call(&self, args: &Value) -> String {
        format!("{} {}", self.name(), args)
    }
    async fn call(&self, args: Value) -> Result<String, ToolError>;
}

/// Decides whether a tool with `Policy::Ask` may run.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, tool: &str, summary: &str) -> bool;
}

pub struct DenyAll;
pub struct AllowAll;

#[async_trait]
impl Approver for DenyAll {
    async fn approve(&self, _: &str, _: &str) -> bool {
        false
    }
}

#[async_trait]
impl Approver for AllowAll {
    async fn approve(&self, _: &str, _: &str) -> bool {
        true
    }
}

/// Tool definition in the OpenAI `tools` array format.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ToolSpec {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: ToolSpecFunction,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ToolSpecFunction {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub output: String,
    pub is_error: bool,
}

impl ToolOutcome {
    fn ok(output: String) -> Self {
        Self {
            output,
            is_error: false,
        }
    }
    fn err(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
        }
    }
}

struct Entry {
    tool: Arc<dyn Tool>,
    policy: Policy,
}

pub struct ToolRegistry {
    tools: BTreeMap<String, Entry>,
    max_output_bytes: usize,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new(32 * 1024)
    }
}

impl ToolRegistry {
    pub fn new(max_output_bytes: usize) -> Self {
        Self {
            tools: BTreeMap::new(),
            max_output_bytes,
        }
    }

    /// Registry with the built-in tools, gated by `cfg` and confined to `workspace_root`.
    pub fn from_config(cfg: &ToolsConfig, workspace_root: PathBuf) -> Self {
        let root = std::fs::canonicalize(&workspace_root).unwrap_or(workspace_root);
        let mut r = Self::new(cfg.max_output_bytes);
        r.register(Arc::new(ReadFile { root: root.clone() }), cfg.read_file);
        r.register(Arc::new(WriteFile { root: root.clone() }), cfg.write_file);
        r.register(
            Arc::new(Shell {
                root,
                timeout: Duration::from_secs(cfg.shell_timeout_secs),
                allowlist: cfg.shell_allowlist.clone(),
            }),
            cfg.shell,
        );
        r.register(
            Arc::new(Fetch {
                timeout: Duration::from_secs(cfg.fetch_timeout_secs),
                max_bytes: cfg.max_output_bytes,
            }),
            cfg.fetch,
        );
        r
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>, policy: Policy) {
        self.tools
            .insert(tool.name().to_string(), Entry { tool, policy });
    }

    pub fn policy(&self, name: &str) -> Option<Policy> {
        self.tools.get(name).map(|e| e.policy)
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// Specs for every tool that is not denied.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .filter(|e| e.policy != Policy::Deny)
            .map(|e| ToolSpec {
                kind: "function",
                function: ToolSpecFunction {
                    name: e.tool.name().to_string(),
                    description: e.tool.description().to_string(),
                    parameters: e.tool.parameters(),
                },
            })
            .collect()
    }

    /// Run a tool call as produced by a model. Never panics or errors: every failure
    /// becomes an `is_error` outcome so it can be fed back to the model.
    pub async fn dispatch(
        &self,
        name: &str,
        raw_args: &str,
        approver: &dyn Approver,
    ) -> ToolOutcome {
        let Some(entry) = self.tools.get(name) else {
            return ToolOutcome::err(format!("unknown tool `{name}`"));
        };
        let args: Value = if raw_args.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(raw_args) {
                Ok(v) => v,
                Err(e) => return ToolOutcome::err(format!("arguments are not valid JSON: {e}")),
            }
        };
        match entry.policy {
            Policy::Deny => {
                return ToolOutcome::err(format!("tool `{name}` is disabled by policy"));
            }
            Policy::Ask => {
                let summary = entry.tool.describe_call(&args);
                if !approver.approve(name, &summary).await {
                    return ToolOutcome::err(format!("the user declined to run `{name}`"));
                }
            }
            Policy::Allow => {}
        }
        match entry.tool.call(args).await {
            Ok(out) => ToolOutcome::ok(truncate(out, self.max_output_bytes)),
            Err(e) => ToolOutcome::err(truncate(e.to_string(), self.max_output_bytes)),
        }
    }
}

/// Truncate to at most `max` bytes on a char boundary, noting the cut.
pub fn truncate(mut s: String, max: usize) -> String {
    if s.len() <= max {
        return s;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    s.push_str("\n[output truncated]");
    s
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArgs(format!("missing string field `{key}`")))
}

/// Lexically normalise (`.`/`..`) without touching the filesystem.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve `requested` against `root` and ensure the result, after following symlinks in
/// its existing part, stays inside `root`. `root` must already be canonical.
pub fn confine(root: &Path, requested: &str) -> Result<PathBuf, ToolError> {
    let joined = normalize(&root.join(requested));
    let mut existing = joined.as_path();
    while !existing.exists() {
        existing = existing
            .parent()
            .ok_or_else(|| ToolError::Failed("path has no existing ancestor".into()))?;
    }
    let canon = std::fs::canonicalize(existing)
        .map_err(|e| ToolError::Failed(format!("cannot resolve path: {e}")))?;
    if !canon.starts_with(root) {
        return Err(ToolError::Failed(format!(
            "path `{requested}` is outside the workspace"
        )));
    }
    Ok(joined)
}

pub struct ReadFile {
    root: PathBuf,
}

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a UTF-8 text file inside the workspace."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"path":{"type":"string","description":"Path relative to the workspace"}},"required":["path"]})
    }
    fn describe_call(&self, args: &Value) -> String {
        format!("read file {}", args["path"].as_str().unwrap_or("?"))
    }
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let path = confine(&self.root, str_arg(&args, "path")?)?;
        tokio::fs::read_to_string(&path)
            .await
            .map_err(|e| ToolError::Failed(format!("{}: {e}", path.display())))
    }
}

pub struct WriteFile {
    root: PathBuf,
}

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Create or overwrite a text file inside the workspace."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string","description":"Path relative to the workspace"},
            "content":{"type":"string"}},"required":["path","content"]})
    }
    fn describe_call(&self, args: &Value) -> String {
        format!(
            "write {} bytes to {}",
            args["content"].as_str().map(str::len).unwrap_or(0),
            args["path"].as_str().unwrap_or("?")
        )
    }
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let content = str_arg(&args, "content")?;
        let path = confine(&self.root, str_arg(&args, "path")?)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| ToolError::Failed(format!("{}: {e}", parent.display())))?;
        }
        tokio::fs::write(&path, content)
            .await
            .map_err(|e| ToolError::Failed(format!("{}: {e}", path.display())))?;
        Ok(format!(
            "wrote {} bytes to {}",
            content.len(),
            path.display()
        ))
    }
}

pub struct Shell {
    root: PathBuf,
    timeout: Duration,
    allowlist: Vec<String>,
}

const SHELL_META: &[char] = &[
    ';', '&', '|', '<', '>', '$', '`', '\n', '(', ')', '\\', '"', '\'', '*', '?',
];

impl Shell {
    fn build_command(&self, command: &str) -> Result<tokio::process::Command, ToolError> {
        if self.allowlist.is_empty() {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg(command);
            return Ok(c);
        }
        if command.contains(SHELL_META) {
            return Err(ToolError::Failed(
                "shell syntax is not allowed when shell_allowlist is set".into(),
            ));
        }
        let mut parts = command.split_whitespace();
        let prog = parts
            .next()
            .ok_or_else(|| ToolError::InvalidArgs("empty command".into()))?;
        if !self.allowlist.iter().any(|a| a == prog) {
            return Err(ToolError::Failed(format!(
                "`{prog}` is not in shell_allowlist"
            )));
        }
        let mut c = tokio::process::Command::new(prog);
        c.args(parts);
        Ok(c)
    }
}

#[async_trait]
impl Tool for Shell {
    fn name(&self) -> &str {
        "shell"
    }
    fn description(&self) -> &str {
        "Run a command in the workspace directory and return its exit code, stdout and stderr."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"]})
    }
    fn describe_call(&self, args: &Value) -> String {
        format!("run `{}`", args["command"].as_str().unwrap_or("?"))
    }
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let command = str_arg(&args, "command")?;
        let mut cmd = self.build_command(command)?;
        cmd.current_dir(&self.root)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| ToolError::Failed(format!("timed out after {}s", self.timeout.as_secs())))?
            .map_err(|e| ToolError::Failed(format!("failed to start: {e}")))?;
        Ok(format!(
            "exit code: {}\nstdout:\n{}\nstderr:\n{}",
            out.status.code().map_or("signal".into(), |c| c.to_string()),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

pub struct Fetch {
    timeout: Duration,
    max_bytes: usize,
}

#[async_trait]
impl Tool for Fetch {
    fn name(&self) -> &str {
        "fetch"
    }
    fn description(&self) -> &str {
        "HTTP GET an http(s) URL and return the response body as text."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"url":{"type":"string"}},"required":["url"]})
    }
    fn describe_call(&self, args: &Value) -> String {
        format!("GET {}", args["url"].as_str().unwrap_or("?"))
    }
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let url = str_arg(&args, "url")?;
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(ToolError::InvalidArgs(
                "only http(s) URLs are allowed".into(),
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(self.timeout)
            .build()
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let mut resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let status = resp.status();
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?
        {
            body.extend_from_slice(&chunk);
            if body.len() > self.max_bytes {
                break;
            }
        }
        Ok(format!(
            "status: {status}\n{}",
            String::from_utf8_lossy(&body)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "echo"
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        async fn call(&self, args: Value) -> Result<String, ToolError> {
            Ok(str_arg(&args, "text")?.to_string())
        }
    }

    struct CountingApprover(AtomicUsize, bool);

    #[async_trait]
    impl Approver for CountingApprover {
        async fn approve(&self, _: &str, _: &str) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst);
            self.1
        }
    }

    fn registry(policy: Policy) -> ToolRegistry {
        let mut r = ToolRegistry::new(64);
        r.register(Arc::new(Echo), policy);
        r
    }

    #[tokio::test]
    async fn dispatch_runs_allowed_tool() {
        let out = registry(Policy::Allow)
            .dispatch("echo", r#"{"text":"hi"}"#, &DenyAll)
            .await;
        assert_eq!(out, ToolOutcome::ok("hi".into()));
    }

    #[tokio::test]
    async fn dispatch_reports_unknown_tool_bad_json_and_bad_args() {
        let r = registry(Policy::Allow);
        assert!(r.dispatch("nope", "{}", &AllowAll).await.is_error);
        let bad = r.dispatch("echo", "{oops", &AllowAll).await;
        assert!(bad.is_error && bad.output.contains("not valid JSON"));
        let missing = r.dispatch("echo", "", &AllowAll).await;
        assert!(missing.is_error && missing.output.contains("`text`"));
    }

    #[tokio::test]
    async fn deny_policy_blocks_and_hides_tool() {
        let r = registry(Policy::Deny);
        assert!(r.specs().is_empty());
        let out = r.dispatch("echo", r#"{"text":"x"}"#, &AllowAll).await;
        assert!(out.is_error && out.output.contains("disabled"));
    }

    #[tokio::test]
    async fn ask_policy_consults_approver() {
        let r = registry(Policy::Ask);
        let yes = CountingApprover(AtomicUsize::new(0), true);
        assert!(!r.dispatch("echo", r#"{"text":"x"}"#, &yes).await.is_error);
        assert_eq!(yes.0.load(Ordering::SeqCst), 1);
        let no = CountingApprover(AtomicUsize::new(0), false);
        let out = r.dispatch("echo", r#"{"text":"x"}"#, &no).await;
        assert!(out.is_error && out.output.contains("declined"));
        assert_eq!(r.specs().len(), 1);
    }

    #[tokio::test]
    async fn allow_policy_does_not_prompt() {
        let a = CountingApprover(AtomicUsize::new(0), false);
        registry(Policy::Allow)
            .dispatch("echo", r#"{"text":"x"}"#, &a)
            .await;
        assert_eq!(a.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn output_is_truncated_on_char_boundary() {
        let out = registry(Policy::Allow)
            .dispatch(
                "echo",
                &json!({"text": "é".repeat(100)}).to_string(),
                &AllowAll,
            )
            .await;
        assert!(out.output.ends_with("[output truncated]"));
        assert!(out.output.len() < 100);
    }

    fn builtin(dir: &Path, tweak: impl FnOnce(&mut ToolsConfig)) -> ToolRegistry {
        let mut cfg = ToolsConfig {
            read_file: Policy::Allow,
            write_file: Policy::Allow,
            shell: Policy::Allow,
            fetch: Policy::Deny,
            ..ToolsConfig::default()
        };
        tweak(&mut cfg);
        ToolRegistry::from_config(&cfg, dir.to_path_buf())
    }

    #[tokio::test]
    async fn builtin_defaults_are_gated() {
        let dir = tempfile::tempdir().unwrap();
        let r = ToolRegistry::from_config(&ToolsConfig::default(), dir.path().to_path_buf());
        assert_eq!(r.names(), ["fetch", "read_file", "shell", "write_file"]);
        let out = r
            .dispatch("shell", r#"{"command":"echo hi"}"#, &DenyAll)
            .await;
        assert!(out.is_error && out.output.contains("declined"));
        let out = r
            .dispatch("write_file", r#"{"path":"a","content":"b"}"#, &DenyAll)
            .await;
        assert!(out.is_error);
        assert!(!dir.path().join("a").exists());
    }

    #[tokio::test]
    async fn file_tools_round_trip_and_confine() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |_| {});
        let w = r
            .dispatch(
                "write_file",
                r#"{"path":"sub/a.txt","content":"hello"}"#,
                &DenyAll,
            )
            .await;
        assert!(!w.is_error, "{}", w.output);
        let rd = r
            .dispatch("read_file", r#"{"path":"sub/a.txt"}"#, &DenyAll)
            .await;
        assert_eq!(rd.output, "hello");
        for bad in ["../escape.txt", "/etc/passwd", "sub/../../x"] {
            let out = r
                .dispatch("read_file", &json!({"path": bad}).to_string(), &DenyAll)
                .await;
            assert!(
                out.is_error && out.output.contains("outside"),
                "{bad}: {}",
                out.output
            );
        }
        let out = r
            .dispatch(
                "write_file",
                r#"{"path":"../escape.txt","content":"x"}"#,
                &DenyAll,
            )
            .await;
        assert!(out.is_error);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_escape_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let r = builtin(dir.path(), |_| {});
        let out = r
            .dispatch("read_file", r#"{"path":"link/secret"}"#, &DenyAll)
            .await;
        assert!(out.is_error && out.output.contains("outside"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_runs_in_workspace_with_timeout_and_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.shell_timeout_secs = 1);
        let out = r
            .dispatch("shell", r#"{"command":"echo hi; pwd"}"#, &DenyAll)
            .await;
        assert!(!out.is_error);
        assert!(out.output.contains("exit code: 0") && out.output.contains("hi"));
        let slow = r
            .dispatch("shell", r#"{"command":"sleep 5"}"#, &DenyAll)
            .await;
        assert!(slow.is_error && slow.output.contains("timed out"));

        let r = builtin(dir.path(), |c| c.shell_allowlist = vec!["echo".into()]);
        let ok = r
            .dispatch("shell", r#"{"command":"echo a b"}"#, &DenyAll)
            .await;
        assert!(ok.output.contains("a b"), "{}", ok.output);
        for bad in ["ls", "echo hi; ls", "echo $(ls)"] {
            let out = r
                .dispatch("shell", &json!({"command": bad}).to_string(), &DenyAll)
                .await;
            assert!(out.is_error, "{bad}");
        }
    }

    #[tokio::test]
    async fn fetch_rejects_non_http_schemes() {
        let dir = tempfile::tempdir().unwrap();
        let r = builtin(dir.path(), |c| c.fetch = Policy::Allow);
        let out = r
            .dispatch("fetch", r#"{"url":"file:///etc/passwd"}"#, &DenyAll)
            .await;
        assert!(out.is_error && out.output.contains("http"));
    }

    #[test]
    fn specs_use_openai_function_format() {
        let v = serde_json::to_value(registry(Policy::Allow).specs()).unwrap();
        assert_eq!(v[0]["type"], "function");
        assert_eq!(v[0]["function"]["name"], "echo");
    }
}
