//! Capability-based Tool Sandbox for AgentOS.
//!
//! Every tool invocation checks the calling agent's [`CapabilitySet`] before touching
//! the VFS, spawning a subprocess, or making an outbound HTTP request.

use agentos_core::{AgentId, CapabilitySet, KernelError, Result};
use agentos_vfs::ScopedVfs;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tracing::debug;

/// Execution context passed to a sandboxed tool.
pub struct ToolContext<'a> {
    pub agent_id: AgentId,
    pub capabilities: &'a CapabilitySet,
    pub vfs: &'a ScopedVfs,
}

/// Trait implemented by all tools exposed to agents.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<Value>;
}

/// Registry of available sandboxed tools.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a registry pre-populated with built-in FS, Shell, and HTTP tools.
    pub fn with_builtins() -> Self {
        let mut reg = Self::new();
        reg.register(Arc::new(FsReadTool));
        reg.register(Arc::new(FsWriteTool));
        reg.register(Arc::new(FsListTool));
        reg.register(Arc::new(ShellTool::default()));
        reg.register(Arc::new(HttpGetTool::default()));
        reg
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn list_tools(&self) -> Vec<(&str, &str)> {
        let mut out: Vec<_> = self
            .tools
            .values()
            .map(|t| (t.name(), t.description()))
            .collect();
        out.sort_by_key(|(name, _)| *name);
        out
    }

    pub async fn invoke(&self, name: &str, ctx: &ToolContext<'_>, args: Value) -> Result<Value> {
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| KernelError::ToolError(format!("unknown tool '{name}'")))?;
        debug!(agent_id = %ctx.agent_id, tool = name, "invoking sandboxed tool");
        tool.execute(ctx, args).await
    }
}

/// Read a UTF-8 file from the agent's scoped VFS.
pub struct FsReadTool;

#[async_trait]
impl Tool for FsReadTool {
    fn name(&self) -> &str {
        "fs_read"
    }

    fn description(&self) -> &str {
        "Read a file from the scoped VFS. Args: { \"path\": \"...\" }"
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<Value> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| KernelError::ToolError("fs_read requires string `path`".into()))?;
        ctx.capabilities
            .require(ctx.capabilities.can_fs_read(path), &format!("FsRead({path})"))?;
        let content = ctx.vfs.read_to_string(path).await?;
        Ok(json!({ "path": path, "content": content }))
    }
}

/// Write a UTF-8 file to the agent's scoped VFS.
pub struct FsWriteTool;

#[async_trait]
impl Tool for FsWriteTool {
    fn name(&self) -> &str {
        "fs_write"
    }

    fn description(&self) -> &str {
        "Write a file to the scoped VFS. Args: { \"path\": \"...\", \"content\": \"...\" }"
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<Value> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| KernelError::ToolError("fs_write requires string `path`".into()))?;
        let content = args["content"]
            .as_str()
            .ok_or_else(|| KernelError::ToolError("fs_write requires string `content`".into()))?;
        ctx.capabilities.require(
            ctx.capabilities.can_fs_write(path),
            &format!("FsWrite({path})"),
        )?;
        ctx.vfs.write_bytes(path, content.as_bytes()).await?;
        Ok(json!({ "path": path, "bytes_written": content.len() }))
    }
}

/// List directory entries inside the agent's scoped VFS.
pub struct FsListTool;

#[async_trait]
impl Tool for FsListTool {
    fn name(&self) -> &str {
        "fs_list"
    }

    fn description(&self) -> &str {
        "List files in a VFS directory. Args: { \"path\": \"...\" }"
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<Value> {
        let path = args["path"].as_str().unwrap_or("");
        ctx.capabilities
            .require(ctx.capabilities.can_fs_read(path), &format!("FsRead({path})"))?;
        let entries = ctx.vfs.list_dir(path).await?;
        Ok(json!({ "path": path, "entries": entries }))
    }
}

/// Execute an allowlisted command inside the agent's VFS root with a timeout.
pub struct ShellTool {
    pub default_timeout: Duration,
}

impl Default for ShellTool {
    fn default() -> Self {
        Self {
            default_timeout: Duration::from_secs(5),
        }
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Run an allowlisted command. Args: { \"cmd\": \"...\", \"args\": [\"...\"] }"
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<Value> {
        let cmd = args["cmd"]
            .as_str()
            .ok_or_else(|| KernelError::ToolError("shell requires string `cmd`".into()))?;
        ctx.capabilities
            .require(ctx.capabilities.can_shell(cmd), &format!("ShellExec({cmd})"))?;

        let cmd_args: Vec<String> = args["args"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let timeout_ms = args["timeout_ms"]
            .as_u64()
            .unwrap_or(self.default_timeout.as_millis() as u64);

        let mut command = Command::new(cmd);
        command.args(&cmd_args).current_dir(ctx.vfs.root());

        let output = tokio::time::timeout(Duration::from_millis(timeout_ms), command.output())
            .await
            .map_err(|_| KernelError::ToolError(format!("shell command '{cmd}' timed out")))??;

        Ok(json!({
            "status": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
        }))
    }
}

/// Perform an outbound HTTP GET request to an allowlisted host.
pub struct HttpGetTool {
    client: reqwest::Client,
}

impl Default for HttpGetTool {
    fn default() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self { client }
    }
}

#[async_trait]
impl Tool for HttpGetTool {
    fn name(&self) -> &str {
        "http_get"
    }

    fn description(&self) -> &str {
        "Perform an HTTP GET to an allowlisted host. Args: { \"url\": \"https://...\" }"
    }

    async fn execute(&self, ctx: &ToolContext<'_>, args: Value) -> Result<Value> {
        let url = args["url"]
            .as_str()
            .ok_or_else(|| KernelError::ToolError("http_get requires string `url`".into()))?;
        let host = extract_host(url)
            .ok_or_else(|| KernelError::ToolError(format!("invalid URL '{url}'")))?;
        ctx.capabilities
            .require(ctx.capabilities.can_http(host), &format!("NetHttp({host})"))?;

        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| KernelError::ToolError(format!("http_get failed: {e}")))?;
        let status = resp.status().as_u16();
        let body = resp
            .text()
            .await
            .map_err(|e| KernelError::ToolError(format!("http_get body failed: {e}")))?;

        Ok(json!({ "status": status, "body": body }))
    }
}

fn extract_host(url: &str) -> Option<&str> {
    let without_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host_port = without_scheme.split('/').next()?;
    let host = host_port.split(':').next()?;
    if host.is_empty() { None } else { Some(host) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sandbox_enforces_capabilities() {
        let tmp = std::env::temp_dir().join(format!(
            "agentos_sb_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let vfs = ScopedVfs::new(&tmp).await.unwrap();
        let reg = ToolRegistry::with_builtins();

        let caps = CapabilitySet::new()
            .with_fs_write("out/")
            .with_fs_read("out/")
            .with_shell(vec!["echo".into()]);

        let ctx = ToolContext {
            agent_id: AgentId::new(),
            capabilities: &caps,
            vfs: &vfs,
        };

        // Allowed write + read
        reg.invoke(
            "fs_write",
            &ctx,
            json!({"path": "out/hi.txt", "content": "ok"}),
        )
        .await
        .unwrap();
        let res = reg
            .invoke("fs_read", &ctx, json!({"path": "out/hi.txt"}))
            .await
            .unwrap();
        assert_eq!(res["content"], "ok");

        // Denied write outside prefix
        let err = reg
            .invoke(
                "fs_write",
                &ctx,
                json!({"path": "secret/hi.txt", "content": "no"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::PermissionDenied(_)));

        // Allowed shell
        let sh = reg
            .invoke("shell", &ctx, json!({"cmd": "echo", "args": ["hello"]}))
            .await
            .unwrap();
        assert_eq!(sh["stdout"].as_str().unwrap().trim(), "hello");

        // Denied shell
        let err = reg
            .invoke("shell", &ctx, json!({"cmd": "uname", "args": []}))
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::PermissionDenied(_)));

        // Denied HTTP
        let err = reg
            .invoke("http_get", &ctx, json!({"url": "https://example.com"}))
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::PermissionDenied(_)));

        let _ = tokio::fs::remove_dir_all(&tmp).await;
    }
}
