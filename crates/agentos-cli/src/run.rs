use crate::{live_provider, require_completed};
use agentos_core::{Capability, CapabilitySet, KernelError, ResourceBudget, Result};
use agentos_kernel::{Agent, AgentContext, Kernel};
use agentos_llm::{ChatMessage, LlmGateway, LlmProvider, LlmRequest, MockLlmProvider};
use agentos_sandbox::ToolRegistry;
use agentos_vfs::MemoryStore;
use async_trait::async_trait;
use clap::{Args, ValueEnum};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

const REPLY_FILE: &str = "response.txt";

#[derive(Clone, ValueEnum)]
enum Provider {
    Mock,
    Openai,
}

#[derive(Args)]
pub struct RunArgs {
    /// Text to send as the user message.
    prompt: String,
    /// OpenAI-compatible mode uses OPENAI_API_KEY and optionally OPENAI_BASE_URL.
    #[arg(long, value_enum, default_value = "mock")]
    provider: Provider,
    #[arg(long, default_value = "gpt-4o-mini")]
    model: String,
    /// Root directory for the per-agent reply file.
    #[arg(long, default_value = ".agentos_runtime")]
    root: PathBuf,
    /// Maximum total tokens reported by the provider for this run.
    #[arg(long, default_value_t = 4096, value_parser = clap::value_parser!(u32).range(1..))]
    token_budget: u32,
    /// Wall-clock limit for the entire agent, in milliseconds.
    #[arg(long, default_value_t = 60_000, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_ms: u64,
    /// Print the reply, artifact path and resource usage as one JSON object.
    #[arg(long)]
    json: bool,
}

struct PromptAgent {
    request: LlmRequest,
}

#[async_trait]
impl Agent for PromptAgent {
    fn name(&self) -> &str {
        "prompt"
    }

    async fn run(&mut self, ctx: &mut AgentContext) -> Result<()> {
        let reply = ctx.call_llm(self.request.clone()).await?;
        ctx.call_tool(
            "fs_write",
            json!({ "path": REPLY_FILE, "content": reply.content }),
        )
        .await?;
        Ok(())
    }
}

pub async fn execute(args: RunArgs) -> Result<()> {
    if args.prompt.trim().is_empty() || args.model.trim().is_empty() {
        return Err(KernelError::Other(
            "prompt and model must contain text".into(),
        ));
    }
    let provider: Arc<dyn LlmProvider> = match args.provider {
        Provider::Mock => Arc::new(MockLlmProvider),
        Provider::Openai => {
            let key = std::env::var("OPENAI_API_KEY")
                .ok()
                .filter(|key| !key.trim().is_empty())
                .ok_or_else(|| {
                    KernelError::Other("--provider openai requires OPENAI_API_KEY".into())
                })?;
            live_provider(key)
        }
    };
    let kernel = Kernel::boot(
        &args.root,
        MemoryStore::new(),
        ToolRegistry::with_builtins(),
        LlmGateway::with_default_limits(provider),
    )
    .await?;
    let agent = PromptAgent {
        request: LlmRequest {
            model: args.model,
            messages: vec![ChatMessage::user(args.prompt)],
            max_tokens: Some(args.token_budget),
            temperature: None,
        },
    };
    let id = kernel
        .spawn(
            Box::new(agent),
            CapabilitySet::new()
                .grant(Capability::LlmCall)
                .with_fs_write(REPLY_FILE),
            ResourceBudget {
                max_tokens: Some(args.token_budget.into()),
                max_wall_time_ms: Some(args.timeout_ms),
                max_tool_calls: Some(1),
            },
        )
        .await?;
    require_completed("prompt", kernel.wait(id).await?)?;
    let path = args
        .root
        .join("agents")
        .join(id.0.to_string())
        .join(REPLY_FILE);
    let response = tokio::fs::read_to_string(&path).await?;
    if args.json {
        let info = kernel
            .get_agent(id)
            .await
            .ok_or(KernelError::AgentNotFound(id))?;
        println!(
            "{}",
            json!({ "agent_id": id, "response": response, "artifact": path, "usage": info.usage })
        );
    } else {
        println!("{response}");
        eprintln!("Saved reply to {}", path.display());
    }
    Ok(())
}
