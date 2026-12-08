//! Command-line entry point for AgentOS.

mod run;

use agentos_core::{AgentId, AgentState, CapabilitySet, KernelError, ResourceBudget, Result};
use agentos_kernel::{Agent, AgentContext, Kernel};
use agentos_llm::{
    ChatMessage, LlmGateway, LlmProvider, LlmRequest, MockLlmProvider, OpenAiCompatibleProvider,
};
use agentos_sandbox::ToolRegistry;
use agentos_vfs::MemoryStore;
use async_trait::async_trait;
use clap::{Parser, Subcommand};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "agentos",
    about = "AgentOS - Userspace Micro-OS for AI Agents in Rust"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run one prompt through an agent and save its reply.
    Run(run::RunArgs),
    /// Run a multi-agent demo (Planner + Worker + Restricted Sandbox check).
    Demo {
        /// Root directory for VFS and memory persistence.
        #[arg(long, default_value = ".agentos_runtime")]
        root: PathBuf,
    },
    /// List built-in sandboxed tools.
    Tools,
}

struct WorkerAgent;

#[async_trait]
impl Agent for WorkerAgent {
    fn name(&self) -> &str {
        "worker-1"
    }

    async fn run(&mut self, ctx: &mut AgentContext) -> Result<()> {
        // Wait for a task assignment from the planner over IPC.
        let Some(msg) = ctx.recv_ipc().await? else {
            return Ok(());
        };
        let task = msg.payload["task"].as_str().unwrap_or("summarize status");
        println!("[worker-1] received IPC task from {}: {}", msg.from, task);

        // Call LLM gateway.
        let llm_resp = ctx
            .call_llm(LlmRequest {
                model: "gpt-4o-mini".into(),
                messages: vec![
                    ChatMessage::system("You are a concise worker agent running on AgentOS."),
                    ChatMessage::user(task),
                ],
                max_tokens: Some(128),
                temperature: Some(0.2),
            })
            .await?;

        // Persist output in agent's scoped VFS.
        ctx.call_tool(
            "fs_write",
            json!({
                "path": "artifacts/summary.txt",
                "content": llm_resp.content
            }),
        )
        .await?;

        // Run allowlisted shell command.
        let sh = ctx
            .call_tool(
                "shell",
                json!({"cmd": "echo", "args": ["sandboxed-shell-ok"]}),
            )
            .await?;

        // Save in shared memory store and reply to planner.
        ctx.shared_mem_set("latest_summary", json!(llm_resp.content))
            .await?;
        ctx.publish(
            "agent.events",
            json!({"event": "task_done", "agent": "worker-1"}),
        )
        .await?;
        ctx.send_ipc(
            msg.from,
            json!({
                "status": "completed",
                "shell_stdout": sh["stdout"].as_str().unwrap_or("").trim(),
                "summary": llm_resp.content,
            }),
        )
        .await?;

        Ok(())
    }
}

struct PlannerAgent {
    worker_id: AgentId,
}

#[async_trait]
impl Agent for PlannerAgent {
    fn name(&self) -> &str {
        "planner-0"
    }

    async fn run(&mut self, ctx: &mut AgentContext) -> Result<()> {
        let mut events = ctx.subscribe("agent.events").await?;
        let worker = self.worker_id;

        println!("[planner-0] dispatching task to worker {worker}");
        ctx.send_ipc(
            worker,
            json!({"task": "Generate a brief health report for AgentOS subsystems."}),
        )
        .await?;

        if let Some(reply) = ctx.recv_ipc().await? {
            println!(
                "[planner-0] received worker reply: status={}, shell={}",
                reply.payload["status"], reply.payload["shell_stdout"]
            );
        }

        if let Ok(ev) = events.try_recv() {
            println!("[planner-0] observed pub/sub event: {}", ev.payload);
        }

        // Demonstrate capability-based sandbox denial.
        let denied = ctx
            .call_tool("http_get", json!({"url": "https://example.com"}))
            .await;
        println!(
            "[planner-0] unpermitted http_get result: {:?}",
            denied.err()
        );

        Ok(())
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Demo {
        root: PathBuf::from(".agentos_runtime"),
    }) {
        Commands::Run(args) => run::execute(args).await?,
        Commands::Tools => {
            let reg = ToolRegistry::with_builtins();
            println!("Registered AgentOS Sandbox Tools:");
            for (name, desc) in reg.list_tools() {
                println!("  - {name}: {desc}");
            }
        }
        Commands::Demo { root } => {
            run_demo(root).await?;
        }
    }

    Ok(())
}

fn live_provider(key: String) -> Arc<dyn LlmProvider> {
    let base = std::env::var("OPENAI_BASE_URL")
        .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
    Arc::new(OpenAiCompatibleProvider::new(base, key))
}

fn require_completed(name: &str, state: AgentState) -> Result<()> {
    match state {
        AgentState::Completed => Ok(()),
        AgentState::Failed(reason) => Err(KernelError::Other(format!("{name} failed: {reason}"))),
        other => Err(KernelError::Other(format!(
            "{name} ended in state {other:?}"
        ))),
    }
}

async fn run_demo(root: PathBuf) -> Result<()> {
    let provider: Arc<dyn LlmProvider> = match std::env::var("OPENAI_API_KEY") {
        Ok(key) if !key.is_empty() => {
            println!("Using OpenAiCompatibleProvider");
            live_provider(key)
        }
        _ => {
            println!("Using MockLlmProvider (set OPENAI_API_KEY to use a live model)");
            Arc::new(MockLlmProvider)
        }
    };

    let memory = MemoryStore::with_persistence(root.join("memory.json")).await?;
    let kernel = Kernel::boot(
        &root,
        memory,
        ToolRegistry::with_builtins(),
        LlmGateway::with_default_limits(provider),
    )
    .await?;

    let worker_caps = CapabilitySet::standard_agent().with_shell(vec!["echo".into()]);
    let worker_id = kernel
        .spawn(
            Box::new(WorkerAgent),
            worker_caps,
            ResourceBudget {
                max_tokens: Some(2_000),
                max_wall_time_ms: Some(10_000),
                max_tool_calls: Some(10),
            },
        )
        .await?;

    let planner_id = kernel
        .spawn(
            Box::new(PlannerAgent { worker_id }),
            CapabilitySet::standard_agent(),
            ResourceBudget {
                max_tokens: Some(1_000),
                max_wall_time_ms: Some(10_000),
                max_tool_calls: Some(5),
            },
        )
        .await?;

    let worker_state = kernel.wait(worker_id).await?;
    if worker_state != AgentState::Completed {
        kernel.kill(planner_id).await?;
    }
    let planner_state = kernel.wait(planner_id).await?;

    println!("\n=== AgentOS Process Table ===");
    println!(
        "{:<10} {:<12} {:<12} {:<8} {:<8} {:<8}",
        "ID", "NAME", "STATE", "TOKENS", "TOOLS", "TIME(ms)"
    );
    for info in kernel.list_agents().await {
        println!(
            "{:<10} {:<12} {:<12} {:<8} {:<8} {:<8}",
            info.id.to_string(),
            info.name,
            format!("{:?}", info.state),
            info.usage.tokens_used,
            info.usage.tool_calls,
            info.usage.elapsed_ms,
        );
    }

    require_completed("worker", worker_state)?;
    require_completed("planner", planner_state)
}
