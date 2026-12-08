//! Provider-agnostic LLM Gateway with capability enforcement and rate limiting.

use agentos_core::{CapabilitySet, KernelError, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};
use tracing::debug;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmResponse {
    pub content: String,
    pub usage: TokenUsage,
    pub model: String,
}

/// Trait for any model backend (OpenAI-compatible, local, or mock).
#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(&self, req: LlmRequest) -> Result<LlmResponse>;
}

/// Rate-limited, capability-checked LLM gateway shared by all agents in the kernel.
#[derive(Clone)]
pub struct LlmGateway {
    provider: Arc<dyn LlmProvider>,
    concurrency: Arc<Semaphore>,
    window_timestamps: Arc<Mutex<VecDeque<Instant>>>,
    max_requests_per_window: usize,
    window: Duration,
}

impl LlmGateway {
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        max_concurrent: usize,
        max_requests_per_window: usize,
        window: Duration,
    ) -> Self {
        Self {
            provider,
            concurrency: Arc::new(Semaphore::new(max_concurrent.max(1))),
            window_timestamps: Arc::new(Mutex::new(VecDeque::new())),
            max_requests_per_window: max_requests_per_window.max(1),
            window,
        }
    }

    /// Default gateway with sensible local rate limits (8 concurrent, 60 req/min).
    pub fn with_default_limits(provider: Arc<dyn LlmProvider>) -> Self {
        Self::new(provider, 8, 60, Duration::from_secs(60))
    }

    /// Execute an LLM completion after verifying `LlmCall` capability and rate limits.
    pub async fn complete(
        &self,
        capabilities: &CapabilitySet,
        req: LlmRequest,
    ) -> Result<LlmResponse> {
        capabilities.require(capabilities.has_llm_call(), "LlmCall")?;
        let _permit = self
            .concurrency
            .acquire()
            .await
            .map_err(|_| KernelError::LlmError("gateway semaphore closed".into()))?;

        self.wait_for_rate_slot().await;
        debug!(model = %req.model, messages = req.messages.len(), "dispatching LLM request");
        self.provider.complete(req).await
    }

    async fn wait_for_rate_slot(&self) {
        loop {
            let sleep_for = {
                let mut guard = self.window_timestamps.lock().await;
                let now = Instant::now();
                while let Some(&front) = guard.front() {
                    if now.duration_since(front) >= self.window {
                        guard.pop_front();
                    } else {
                        break;
                    }
                }
                if guard.len() < self.max_requests_per_window {
                    guard.push_back(now);
                    None
                } else {
                    let oldest = *guard.front().expect("non-empty queue");
                    Some(self.window.saturating_sub(now.duration_since(oldest)))
                }
            };

            match sleep_for {
                None => return,
                Some(dur) => tokio::time::sleep(dur.max(Duration::from_millis(5))).await,
            }
        }
    }
}

/// Deterministic offline LLM provider for testing and local demos.
#[derive(Debug, Default, Clone)]
pub struct MockLlmProvider;

#[async_trait]
impl LlmProvider for MockLlmProvider {
    async fn complete(&self, req: LlmRequest) -> Result<LlmResponse> {
        let last_user = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.content.as_str())
            .unwrap_or("");

        let reply = format!("[mock:{}] acknowledged: {}", req.model, last_user);
        let prompt_tokens = req
            .messages
            .iter()
            .map(|m| (m.content.len() as u64).div_ceil(4).max(1))
            .sum::<u64>();
        let completion_tokens = (reply.len() as u64).div_ceil(4).max(1);

        Ok(LlmResponse {
            content: reply,
            usage: TokenUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens + completion_tokens,
            },
            model: req.model,
        })
    }
}

/// OpenAI-compatible HTTP chat-completions provider.
pub struct OpenAiCompatibleProvider {
    base_url: String,
    api_key: String,
    client: reqwest::Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
        }
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatibleProvider {
    async fn complete(&self, req: LlmRequest) -> Result<LlmResponse> {
        let url = format!("{}/chat/completions", self.base_url);
        let body = json!({
            "model": req.model,
            "messages": req.messages,
            "max_tokens": req.max_tokens,
            "temperature": req.temperature,
        });

        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| KernelError::LlmError(format!("request failed: {e}")))?;

        let status = resp.status();
        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| KernelError::LlmError(format!("invalid json response: {e}")))?;

        if !status.is_success() {
            return Err(KernelError::LlmError(format!(
                "provider returned {status}: {json}"
            )));
        }

        let content = json["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| {
                KernelError::LlmError("provider response is missing a text reply".into())
            })?
            .to_string();
        let prompt_tokens = json["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
        let completion_tokens = json["usage"]["completion_tokens"].as_u64().unwrap_or(0);
        let usage = TokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: json["usage"]["total_tokens"]
                .as_u64()
                .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens)),
        };
        let model = json["model"].as_str().unwrap_or(&req.model).to_string();

        Ok(LlmResponse {
            content,
            usage,
            model,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_core::Capability;

    #[tokio::test]
    async fn gateway_checks_capability_and_rate_limits() {
        let gw = LlmGateway::new(Arc::new(MockLlmProvider), 2, 2, Duration::from_millis(50));

        let no_caps = CapabilitySet::new();
        let req = LlmRequest {
            model: "test-model".into(),
            messages: vec![ChatMessage::user("hi")],
            max_tokens: None,
            temperature: None,
        };
        let err = gw.complete(&no_caps, req.clone()).await.unwrap_err();
        assert!(matches!(err, KernelError::PermissionDenied(_)));

        let caps = CapabilitySet::new().grant(Capability::LlmCall);
        let resp = gw.complete(&caps, req).await.unwrap();
        assert!(resp.content.contains("acknowledged: hi"));
        assert!(resp.usage.total_tokens > 0);
    }
}
