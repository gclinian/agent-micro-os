//! Core types, capability-based security primitives, resource budgets, and errors for AgentOS.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use uuid::Uuid;

/// Unique identifier for an agent running on the AgentOS kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentId(pub Uuid);

impl AgentId {
    /// Generate a new random [`AgentId`].
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for AgentId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Short prefix for readable logs while preserving uniqueness in structs.
        let s = self.0.to_string();
        write!(f, "{}", &s[..8])
    }
}

/// Lifecycle state of an agent managed by the kernel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentState {
    Pending,
    Running,
    Paused,
    /// A kill was requested and the kernel is cleaning up the process.
    Stopping,
    Completed,
    Killed,
    Failed(String),
}

impl AgentState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Killed | Self::Failed(_))
    }
}

/// Fine-grained capabilities granted to an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Capability {
    /// Read files under a virtual path prefix (use `"*"` for full agent VFS).
    FsRead { prefix: String },
    /// Write files under a virtual path prefix (use `"*"` for full agent VFS).
    FsWrite { prefix: String },
    /// Execute allowlisted shell commands (use `"*"` to allow any command).
    ShellExec { allowed_commands: Vec<String> },
    /// Make outbound HTTP requests to allowlisted hosts (use `"*"` for any host).
    NetHttp { allowed_hosts: Vec<String> },
    /// Send point-to-point IPC messages to other agents.
    IpcSend,
    /// Publish or subscribe to IPC pub/sub topics.
    IpcPubSub,
    /// Invoke the LLM gateway.
    LlmCall,
    /// Read/write the agent memory/KV store.
    MemoryAccess,
}

/// Set of capabilities assigned to an agent at spawn time.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CapabilitySet {
    capabilities: Vec<Capability>,
}

impl CapabilitySet {
    pub fn new() -> Self {
        Self {
            capabilities: Vec::new(),
        }
    }

    pub fn grant(mut self, cap: Capability) -> Self {
        self.capabilities.push(cap);
        self
    }

    pub fn with_fs_read(self, prefix: impl Into<String>) -> Self {
        self.grant(Capability::FsRead {
            prefix: prefix.into(),
        })
    }

    pub fn with_fs_write(self, prefix: impl Into<String>) -> Self {
        self.grant(Capability::FsWrite {
            prefix: prefix.into(),
        })
    }

    pub fn with_shell(self, allowed_commands: Vec<String>) -> Self {
        self.grant(Capability::ShellExec { allowed_commands })
    }

    pub fn with_http(self, allowed_hosts: Vec<String>) -> Self {
        self.grant(Capability::NetHttp { allowed_hosts })
    }

    /// Standard non-privileged capabilities for a typical reasoning agent.
    pub fn standard_agent() -> Self {
        Self::new()
            .with_fs_read("*")
            .with_fs_write("*")
            .grant(Capability::IpcSend)
            .grant(Capability::IpcPubSub)
            .grant(Capability::LlmCall)
            .grant(Capability::MemoryAccess)
    }

    pub fn can_fs_read(&self, path: &str) -> bool {
        let normalized = path.trim_start_matches('/');
        self.capabilities.iter().any(|c| match c {
            Capability::FsRead { prefix } => {
                prefix == "*" || normalized.starts_with(prefix.trim_start_matches('/'))
            }
            _ => false,
        })
    }

    pub fn can_fs_write(&self, path: &str) -> bool {
        let normalized = path.trim_start_matches('/');
        self.capabilities.iter().any(|c| match c {
            Capability::FsWrite { prefix } => {
                prefix == "*" || normalized.starts_with(prefix.trim_start_matches('/'))
            }
            _ => false,
        })
    }

    pub fn can_shell(&self, cmd: &str) -> bool {
        self.capabilities.iter().any(|c| match c {
            Capability::ShellExec { allowed_commands } => allowed_commands
                .iter()
                .any(|allowed| allowed == "*" || allowed == cmd),
            _ => false,
        })
    }

    pub fn can_http(&self, host: &str) -> bool {
        self.capabilities.iter().any(|c| match c {
            Capability::NetHttp { allowed_hosts } => allowed_hosts
                .iter()
                .any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(host)),
            _ => false,
        })
    }

    pub fn has_ipc_send(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| matches!(c, Capability::IpcSend))
    }

    pub fn has_ipc_pubsub(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| matches!(c, Capability::IpcPubSub))
    }

    pub fn has_llm_call(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| matches!(c, Capability::LlmCall))
    }

    pub fn has_memory_access(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| matches!(c, Capability::MemoryAccess))
    }

    pub fn require(&self, allowed: bool, cap_desc: &str) -> Result<()> {
        if allowed {
            Ok(())
        } else {
            Err(KernelError::PermissionDenied(cap_desc.to_string()))
        }
    }
}

/// Resource limits enforced by the kernel scheduler for an agent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceBudget {
    pub max_tokens: Option<u64>,
    pub max_wall_time_ms: Option<u64>,
    pub max_tool_calls: Option<u32>,
}

/// Snapshot of resources consumed by an agent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceUsage {
    pub tokens_used: u64,
    pub tool_calls: u32,
    pub elapsed_ms: u64,
}

/// Message passed over the AgentOS IPC bus.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcMessage {
    pub id: Uuid,
    pub from: AgentId,
    pub to: Option<AgentId>,
    pub topic: Option<String>,
    pub payload: serde_json::Value,
    pub timestamp_ms: u64,
}

impl IpcMessage {
    pub fn direct(from: AgentId, to: AgentId, payload: serde_json::Value) -> Self {
        Self {
            id: Uuid::new_v4(),
            from,
            to: Some(to),
            topic: None,
            payload,
            timestamp_ms: now_ms(),
        }
    }

    pub fn broadcast(from: AgentId, topic: impl Into<String>, payload: serde_json::Value) -> Self {
        Self {
            id: Uuid::new_v4(),
            from,
            to: None,
            topic: Some(topic.into()),
            payload,
            timestamp_ms: now_ms(),
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Unified error type across all AgentOS subsystems.
#[derive(Debug, Error)]
pub enum KernelError {
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    #[error("resource budget exceeded: {0}")]
    BudgetExceeded(String),

    #[error("agent not found: {0}")]
    AgentNotFound(AgentId),

    #[error("invalid path: {0}")]
    InvalidPath(String),

    #[error("vfs error: {0}")]
    VfsError(String),

    #[error("tool error: {0}")]
    ToolError(String),

    #[error("llm error: {0}")]
    LlmError(String),

    #[error("ipc error: {0}")]
    IpcError(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, KernelError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_checks() {
        let caps = CapabilitySet::new()
            .with_fs_read("workspace/")
            .with_fs_write("workspace/out")
            .with_shell(vec!["echo".into(), "ls".into()])
            .with_http(vec!["api.example.com".into()]);

        assert!(caps.can_fs_read("/workspace/data.txt"));
        assert!(!caps.can_fs_read("/etc/passwd"));
        assert!(caps.can_fs_write("workspace/out/result.json"));
        assert!(!caps.can_fs_write("workspace/secret.txt"));
        assert!(caps.can_shell("echo"));
        assert!(!caps.can_shell("rm"));
        assert!(caps.can_http("API.EXAMPLE.COM"));
        assert!(!caps.can_http("evil.com"));
        assert!(!caps.has_llm_call());
    }
}
