//! AgentOS Micro-Kernel: async scheduler, lifecycle management (spawn/pause/resume/kill),
//! capability & budget enforcement, and unified AgentContext.

use agentos_core::{
    AgentId, AgentState, CapabilitySet, IpcMessage, KernelError, ResourceBudget, ResourceUsage,
    Result,
};
use agentos_ipc::IpcBus;
use agentos_llm::{LlmGateway, LlmRequest, LlmResponse};
use agentos_sandbox::{ToolContext, ToolRegistry};
use agentos_vfs::{MemoryStore, ScopedVfs};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, RwLock, mpsc, watch};
use tracing::{info, warn};

/// Lifecycle control signals sent from the kernel to a running agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlSignal {
    Run,
    Pause,
    Kill,
}

/// Trait implemented by any agent running on AgentOS.
#[async_trait]
pub trait Agent: Send + Sync {
    fn name(&self) -> &str;
    async fn run(&mut self, ctx: &mut AgentContext) -> Result<()>;
}

/// Snapshot of an agent's status and resource consumption.
#[derive(Debug, Clone)]
pub struct AgentInfo {
    pub id: AgentId,
    pub name: String,
    pub state: AgentState,
    pub usage: ResourceUsage,
}

/// Syscall-like context passed to an agent during execution.
pub struct AgentContext {
    pub id: AgentId,
    pub name: String,
    capabilities: CapabilitySet,
    budget: ResourceBudget,
    usage: Arc<Mutex<ResourceUsage>>,
    started_at: Instant,
    ipc: IpcBus,
    mailbox: mpsc::Receiver<IpcMessage>,
    vfs: ScopedVfs,
    memory: MemoryStore,
    tools: ToolRegistry,
    llm: LlmGateway,
    control_rx: watch::Receiver<ControlSignal>,
}

impl AgentContext {
    pub fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    pub fn vfs(&self) -> &ScopedVfs {
        &self.vfs
    }

    /// Cooperative scheduling point: handles Pause/Kill signals and enforces budgets.
    pub async fn checkpoint(&mut self) -> Result<()> {
        loop {
            let sig = *self.control_rx.borrow();
            match sig {
                ControlSignal::Run => break,
                ControlSignal::Kill => {
                    return Err(KernelError::Other("agent killed by kernel".into()));
                }
                ControlSignal::Pause => {
                    if self.control_rx.changed().await.is_err() {
                        return Err(KernelError::Other("kernel control channel closed".into()));
                    }
                }
            }
        }

        let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
        let mut usage = self.usage.lock().await;
        usage.elapsed_ms = elapsed_ms;

        if let Some(max_ms) = self.budget.max_wall_time_ms
            && elapsed_ms > max_ms
        {
            return Err(KernelError::BudgetExceeded(format!(
                "wall time {elapsed_ms}ms exceeded limit {max_ms}ms"
            )));
        }
        if let Some(max_tok) = self.budget.max_tokens
            && usage.tokens_used > max_tok
        {
            return Err(KernelError::BudgetExceeded(format!(
                "tokens {} exceeded limit {max_tok}",
                usage.tokens_used
            )));
        }
        if let Some(max_tools) = self.budget.max_tool_calls
            && usage.tool_calls > max_tools
        {
            return Err(KernelError::BudgetExceeded(format!(
                "tool calls {} exceeded limit {max_tools}",
                usage.tool_calls
            )));
        }

        Ok(())
    }

    /// Send a point-to-point IPC message to another agent.
    pub async fn send_ipc(&mut self, to: AgentId, payload: Value) -> Result<()> {
        self.checkpoint().await?;
        self.capabilities
            .require(self.capabilities.has_ipc_send(), "IpcSend")?;
        self.ipc
            .send(IpcMessage::direct(self.id, to, payload))
            .await
    }

    /// Publish an event to an IPC pub/sub topic.
    pub async fn publish(&mut self, topic: impl Into<String>, payload: Value) -> Result<usize> {
        self.checkpoint().await?;
        self.capabilities
            .require(self.capabilities.has_ipc_pubsub(), "IpcPubSub")?;
        let topic = topic.into();
        self.ipc
            .publish(topic.clone(), IpcMessage::broadcast(self.id, topic, payload))
            .await
    }

    /// Subscribe to an IPC pub/sub topic.
    pub async fn subscribe(
        &mut self,
        topic: impl Into<String>,
    ) -> Result<tokio::sync::broadcast::Receiver<IpcMessage>> {
        self.checkpoint().await?;
        self.capabilities
            .require(self.capabilities.has_ipc_pubsub(), "IpcPubSub")?;
        Ok(self.ipc.subscribe(topic).await)
    }

    /// Receive the next direct IPC message from this agent's mailbox.
    pub async fn recv_ipc(&mut self) -> Result<Option<IpcMessage>> {
        self.checkpoint().await?;
        Ok(self.mailbox.recv().await)
    }

    /// Invoke a sandboxed tool, enforcing capability and tool-call budget.
    pub async fn call_tool(&mut self, name: &str, args: Value) -> Result<Value> {
        self.checkpoint().await?;
        {
            let mut usage = self.usage.lock().await;
            usage.tool_calls += 1;
            if let Some(max_tools) = self.budget.max_tool_calls
                && usage.tool_calls > max_tools
            {
                return Err(KernelError::BudgetExceeded(format!(
                    "tool calls {} exceeded limit {max_tools}",
                    usage.tool_calls
                )));
            }
        }

        let tool_ctx = ToolContext {
            agent_id: self.id,
            capabilities: &self.capabilities,
            vfs: &self.vfs,
        };
        self.tools.invoke(name, &tool_ctx, args).await
    }

    /// Call the LLM gateway, enforcing capability and token budget.
    pub async fn call_llm(&mut self, req: LlmRequest) -> Result<LlmResponse> {
        self.checkpoint().await?;
        let resp = self.llm.complete(&self.capabilities, req).await?;
        {
            let mut usage = self.usage.lock().await;
            usage.tokens_used += resp.usage.total_tokens;
            if let Some(max_tok) = self.budget.max_tokens
                && usage.tokens_used > max_tok
            {
                return Err(KernelError::BudgetExceeded(format!(
                    "tokens {} exceeded limit {max_tok}",
                    usage.tokens_used
                )));
            }
        }
        Ok(resp)
    }

    /// Read from this agent's private memory namespace.
    pub async fn mem_get(&self, key: &str) -> Result<Option<Value>> {
        self.capabilities
            .require(self.capabilities.has_memory_access(), "MemoryAccess")?;
        let ns = format!("agent:{}", self.id.0);
        Ok(self.memory.get(&ns, key).await)
    }

    /// Write to this agent's private memory namespace.
    pub async fn mem_set(&self, key: impl Into<String>, value: Value) -> Result<()> {
        self.capabilities
            .require(self.capabilities.has_memory_access(), "MemoryAccess")?;
        let ns = format!("agent:{}", self.id.0);
        self.memory.set(&ns, key, value).await
    }

    /// Read from the shared OS memory namespace.
    pub async fn shared_mem_get(&self, key: &str) -> Result<Option<Value>> {
        self.capabilities
            .require(self.capabilities.has_memory_access(), "MemoryAccess")?;
        Ok(self.memory.get("shared", key).await)
    }

    /// Write to the shared OS memory namespace.
    pub async fn shared_mem_set(&self, key: impl Into<String>, value: Value) -> Result<()> {
        self.capabilities
            .require(self.capabilities.has_memory_access(), "MemoryAccess")?;
        self.memory.set("shared", key, value).await
    }
}

struct ProcessEntry {
    name: String,
    state: Arc<RwLock<AgentState>>,
    usage: Arc<Mutex<ResourceUsage>>,
    control_tx: watch::Sender<ControlSignal>,
    done_notify: Arc<Notify>,
}

/// The AgentOS Micro-Kernel managing agents, IPC, VFS, memory, tools, and LLM gateway.
#[derive(Clone)]
pub struct Kernel {
    vfs_root: PathBuf,
    ipc: IpcBus,
    memory: MemoryStore,
    tools: ToolRegistry,
    llm: LlmGateway,
    processes: Arc<RwLock<HashMap<AgentId, ProcessEntry>>>,
}

impl Kernel {
    /// Boot a new AgentOS kernel instance.
    pub async fn boot(
        vfs_root: impl Into<PathBuf>,
        memory: MemoryStore,
        tools: ToolRegistry,
        llm: LlmGateway,
    ) -> Result<Self> {
        let vfs_root = vfs_root.into();
        tokio::fs::create_dir_all(&vfs_root).await?;
        info!(?vfs_root, "AgentOS kernel booted");
        Ok(Self {
            vfs_root,
            ipc: IpcBus::new(),
            memory,
            tools,
            llm,
            processes: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    pub fn ipc(&self) -> &IpcBus {
        &self.ipc
    }

    pub fn memory(&self) -> &MemoryStore {
        &self.memory
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// Spawn an agent onto the async kernel scheduler.
    pub async fn spawn(
        &self,
        mut agent: Box<dyn Agent>,
        capabilities: CapabilitySet,
        budget: ResourceBudget,
    ) -> Result<AgentId> {
        let id = AgentId::new();
        let name = agent.name().to_string();
        let agent_vfs_dir = self.vfs_root.join("agents").join(id.0.to_string());
        let vfs = ScopedVfs::new(agent_vfs_dir).await?;
        let mailbox = self.ipc.register_agent(id, 64).await;

        let (control_tx, mut control_rx) = watch::channel(ControlSignal::Run);
        let state = Arc::new(RwLock::new(AgentState::Running));
        let usage = Arc::new(Mutex::new(ResourceUsage::default()));
        let done_notify = Arc::new(Notify::new());

        let mut ctx = AgentContext {
            id,
            name: name.clone(),
            capabilities,
            budget: budget.clone(),
            usage: Arc::clone(&usage),
            started_at: Instant::now(),
            ipc: self.ipc.clone(),
            mailbox,
            vfs,
            memory: self.memory.clone(),
            tools: self.tools.clone(),
            llm: self.llm.clone(),
            control_rx: control_rx.clone(),
        };

        self.processes.write().await.insert(
            id,
            ProcessEntry {
                name: name.clone(),
                state: Arc::clone(&state),
                usage: Arc::clone(&usage),
                control_tx,
                done_notify: Arc::clone(&done_notify),
            },
        );

        let ipc_cleanup = self.ipc.clone();
        let state_ref = Arc::clone(&state);
        let usage_ref = Arc::clone(&usage);
        let notify_ref = Arc::clone(&done_notify);
        let started_at = Instant::now();

        info!(%id, agent = %name, "spawning agent");

        tokio::spawn(async move {
            let kill_fut = async {
                loop {
                    if *control_rx.borrow() == ControlSignal::Kill {
                        break;
                    }
                    if control_rx.changed().await.is_err() {
                        break;
                    }
                }
            };

            let timeout_fut = async {
                match budget.max_wall_time_ms {
                    Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                    None => std::future::pending::<()>().await,
                }
            };

            let final_state = tokio::select! {
                res = agent.run(&mut ctx) => {
                    match res {
                        Ok(()) => AgentState::Completed,
                        Err(e) => {
                            if *ctx.control_rx.borrow() == ControlSignal::Kill {
                                AgentState::Killed
                            } else {
                                AgentState::Failed(e.to_string())
                            }
                        }
                    }
                }
                _ = kill_fut => {
                    warn!(%id, agent = %name, "agent killed");
                    AgentState::Killed
                }
                _ = timeout_fut => {
                    warn!(%id, agent = %name, "agent exceeded wall-time budget");
                    AgentState::Failed("resource budget exceeded: wall time limit".into())
                }
            };

            {
                let mut u = usage_ref.lock().await;
                u.elapsed_ms = started_at.elapsed().as_millis() as u64;
            }
            *state_ref.write().await = final_state.clone();
            ipc_cleanup.unregister_agent(id).await;
            notify_ref.notify_waiters();
            info!(%id, agent = %name, state = ?final_state, "agent exited");
        });

        Ok(id)
    }

    pub async fn pause(&self, id: AgentId) -> Result<()> {
        let guard = self.processes.read().await;
        let entry = guard.get(&id).ok_or(KernelError::AgentNotFound(id))?;
        let _ = entry.control_tx.send(ControlSignal::Pause);
        *entry.state.write().await = AgentState::Paused;
        Ok(())
    }

    pub async fn resume(&self, id: AgentId) -> Result<()> {
        let guard = self.processes.read().await;
        let entry = guard.get(&id).ok_or(KernelError::AgentNotFound(id))?;
        let _ = entry.control_tx.send(ControlSignal::Run);
        *entry.state.write().await = AgentState::Running;
        Ok(())
    }

    pub async fn kill(&self, id: AgentId) -> Result<()> {
        let guard = self.processes.read().await;
        let entry = guard.get(&id).ok_or(KernelError::AgentNotFound(id))?;
        let _ = entry.control_tx.send(ControlSignal::Kill);
        Ok(())
    }

    /// Wait until the specified agent reaches a terminal state.
    pub async fn wait(&self, id: AgentId) -> Result<AgentState> {
        let (state_ref, notify_ref) = {
            let guard = self.processes.read().await;
            let entry = guard.get(&id).ok_or(KernelError::AgentNotFound(id))?;
            (Arc::clone(&entry.state), Arc::clone(&entry.done_notify))
        };

        loop {
            let current = state_ref.read().await.clone();
            match current {
                AgentState::Completed | AgentState::Killed | AgentState::Failed(_) => {
                    return Ok(current);
                }
                _ => notify_ref.notified().await,
            }
        }
    }

    pub async fn list_agents(&self) -> Vec<AgentInfo> {
        let guard = self.processes.read().await;
        let mut out = Vec::with_capacity(guard.len());
        for (id, entry) in guard.iter() {
            out.push(AgentInfo {
                id: *id,
                name: entry.name.clone(),
                state: entry.state.read().await.clone(),
                usage: entry.usage.lock().await.clone(),
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub async fn get_agent(&self, id: AgentId) -> Option<AgentInfo> {
        let guard = self.processes.read().await;
        let entry = guard.get(&id)?;
        Some(AgentInfo {
            id,
            name: entry.name.clone(),
            state: entry.state.read().await.clone(),
            usage: entry.usage.lock().await.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_llm::{ChatMessage, MockLlmProvider};
    use serde_json::json;

    struct EchoWorker {
        target_reply: Option<AgentId>,
    }

    #[async_trait]
    impl Agent for EchoWorker {
        fn name(&self) -> &str {
            "echo-worker"
        }

        async fn run(&mut self, ctx: &mut AgentContext) -> Result<()> {
            let llm_resp = ctx
                .call_llm(LlmRequest {
                    model: "mock-1".into(),
                    messages: vec![ChatMessage::user("compute 2+2")],
                    max_tokens: Some(32),
                    temperature: None,
                })
                .await?;

            ctx.call_tool(
                "fs_write",
                json!({"path": "report.txt", "content": llm_resp.content}),
            )
            .await?;

            ctx.mem_set("last_reply", json!(llm_resp.content)).await?;

            if let Some(target) = self.target_reply {
                ctx.send_ipc(target, json!({"status": "done"})).await?;
            }
            Ok(())
        }
    }

    struct ForeverAgent;

    #[async_trait]
    impl Agent for ForeverAgent {
        fn name(&self) -> &str {
            "forever"
        }

        async fn run(&mut self, ctx: &mut AgentContext) -> Result<()> {
            loop {
                ctx.checkpoint().await?;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    #[tokio::test]
    async fn kernel_lifecycle_and_budget() {
        let tmp = std::env::temp_dir().join(format!(
            "agentos_kernel_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let kernel = Kernel::boot(
            &tmp,
            MemoryStore::new(),
            ToolRegistry::with_builtins(),
            LlmGateway::with_default_limits(Arc::new(MockLlmProvider)),
        )
        .await
        .unwrap();

        let id = kernel
            .spawn(
                Box::new(EchoWorker { target_reply: None }),
                CapabilitySet::standard_agent(),
                ResourceBudget {
                    max_tokens: Some(500),
                    max_wall_time_ms: Some(5000),
                    max_tool_calls: Some(5),
                },
            )
            .await
            .unwrap();

        let state = kernel.wait(id).await.unwrap();
        assert_eq!(state, AgentState::Completed);

        let info = kernel.get_agent(id).await.unwrap();
        assert_eq!(info.usage.tool_calls, 1);
        assert!(info.usage.tokens_used > 0);

        // Test kill on a long-running agent
        let forever_id = kernel
            .spawn(
                Box::new(ForeverAgent),
                CapabilitySet::standard_agent(),
                ResourceBudget::default(),
            )
            .await
            .unwrap();
        kernel.pause(forever_id).await.unwrap();
        assert_eq!(
            kernel.get_agent(forever_id).await.unwrap().state,
            AgentState::Paused
        );
        kernel.kill(forever_id).await.unwrap();
        let killed_state = kernel.wait(forever_id).await.unwrap();
        assert_eq!(killed_state, AgentState::Killed);

        let _ = tokio::fs::remove_dir_all(&tmp).await;
    }
}
