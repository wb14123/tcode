//! LLM trait and provider implementations.
//!
//! This module contains the core LLM trait definition and implementations
//! for various providers (OpenAI, Claude, Gemini, etc.).

mod bedrock;
mod claude;
mod openai;
mod openai_common;
mod openrouter;
mod rate_limit;
mod sse;
mod token;

#[cfg(test)]
mod token_tests;

#[cfg(test)]
mod bedrock_tests;

#[cfg(test)]
mod claude_tests;

#[cfg(test)]
mod openai_tests;

#[cfg(test)]
mod openrouter_tests;

#[cfg(test)]
mod rate_limit_tests;

#[cfg(test)]
mod sse_tests;

pub use bedrock::Bedrock;
pub use claude::Claude;
pub use openai::{DEFAULT_IMAGE_MODEL, OpenAI};
pub use openrouter::OpenRouter;
pub use token::{GetTokenFn, RenewTokenFn, TokenProvider};

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;
use tokio_stream::Stream;

use serde::{Deserialize, Serialize};

use crate::media::ContentPart;
use crate::tool::Tool;

// ============================================================================
// Shared auth types (used by Claude, OpenAI, and auth crate)
// ============================================================================

/// `User-Agent` identifying this client as the Claude Code CLI.
///
/// Anthropic's OAuth tokens are only accepted when the request is signed as
/// Claude Code, which includes this exact header. The version should track the
/// newest published Claude Code release; check it with:
/// `curl -s https://registry.npmjs.org/@anthropic-ai/claude-code/latest | jq -r .version`
pub const CLAUDE_CLI_USER_AGENT: &str = "claude-cli/2.1.280 (external, cli)";

/// Source of the waits that a subscription usage endpoint requires: the reset
/// moment of a provider rate limit, and the reset moment of the session token
/// usage limit.
///
/// Used as a fallback when the failing response itself carries no usable reset
/// hint, e.g. by querying the subscription usage endpoint. Implementations are
/// shared between a provider and the subagent clones it spawns, so a slow
/// lookup should be cached inside the implementation.
pub trait RateLimitResetSource: Send + Sync {
    /// Moment the rate limit is expected to lift, or `None` when unknown.
    fn reset_at(&self) -> Pin<Box<dyn Future<Output = Option<SystemTime>> + Send>>;

    /// Wait that the session token usage limit requires before a request, or
    /// `None` when the request can go out. `fresh` skips the cache and runs a
    /// lookup unless one is already in flight.
    fn usage_limit_wait(
        &self,
        fresh: bool,
    ) -> Pin<Box<dyn Future<Output = Option<UsageLimitWait>> + Send>>;

    /// Resolves when the session token usage limit changes, so a wait for the
    /// limit can end before its reset time. The future subscribes at call time:
    /// a change after this call resolves it.
    fn limit_changed(&self) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// A wait caused by the session token usage limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageLimitWait {
    /// Limit percentage that the usage reached, 1 to 100.
    pub limit_percent: u8,
    /// Usage percentage of the usage window, rounded to a whole number.
    pub usage_percent: u8,
    /// Moment at which the usage window resets.
    pub reset_at: SystemTime,
}

// ============================================================================
// Reasoning / Thinking types
// ============================================================================

/// Reasoning effort level for thinking models.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ReasoningEffort {
    #[serde(rename = "max", alias = "Max")]
    Max,
    #[serde(rename = "xhigh", alias = "XHigh")]
    XHigh,
    #[serde(rename = "high", alias = "High")]
    High,
    #[serde(rename = "medium", alias = "Medium")]
    Medium,
    #[serde(rename = "low", alias = "Low")]
    Low,
    #[serde(rename = "minimal", alias = "Minimal")]
    Minimal,
}

impl ReasoningEffort {
    /// Canonical string representation (used for OpenAI / OpenRouter / status display).
    pub fn as_str(&self) -> &'static str {
        match self {
            ReasoningEffort::Max => "max",
            ReasoningEffort::XHigh => "xhigh",
            ReasoningEffort::High => "high",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Minimal => "minimal",
        }
    }

    /// Amazon Ergo effort string.
    ///
    /// Ergo accepts `low`, `medium`, `high`, `xhigh`, and `max`. It rejects
    /// `minimal` and `none`, so `Minimal` maps down to `low`.
    pub fn as_ergo_effort(&self) -> &'static str {
        match self {
            ReasoningEffort::Minimal => "low",
            other => other.as_str(),
        }
    }

    /// Claude/Bedrock manual-mode thinking token budget.
    pub fn as_claude_budget(&self) -> u32 {
        match self {
            ReasoningEffort::Minimal => 4000,
            ReasoningEffort::Low => 8000,
            ReasoningEffort::Medium => 16000,
            ReasoningEffort::High => 24000,
            ReasoningEffort::XHigh => 31999,
            ReasoningEffort::Max => 32000,
        }
    }
}

/// Returns true when `model` is an older Claude generation that does not
/// support adaptive thinking and must use manual mode (enabled + budget_tokens).
/// Uses substring matching so it works for both direct API model names
/// (`claude-opus-4-5`) and Bedrock ARN-format model IDs
/// (`us.anthropic.claude-opus-4-5-v1`).
///
/// All unrecognised / future models default to adaptive.
pub(crate) fn is_manual_only_model(model: &str) -> bool {
    model.contains("claude-opus-4-5")
        || model.contains("claude-sonnet-4-5")
        || model.contains("claude-haiku-4-5")
}

/// Returns true when `model` is an Amazon Ergo model.
///
/// Matches the base model ID and the supported inference profiles
/// (`amazon.ergo-1.0`, `us.amazon.ergo-1.0`, `global.amazon.ergo-1.0`).
pub(crate) fn is_amazon_ergo_model(model: &str) -> bool {
    model.contains("amazon.ergo")
}

/// Returns the API-enforced maximum output token limit for a given model.
///
/// Uses substring matching so it works for both direct API model names
/// (`claude-opus-4-8`) and Bedrock ARN-format model IDs
/// (`us.anthropic.claude-opus-4-8-v1`).
///
/// Provider-based fallbacks are used for unrecognised models within a known
/// provider family.  The global fallback is the largest known value so that
/// over-estimating produces a clear API error rather than silent truncation.
pub(crate) fn model_max_output_tokens(model: &str) -> u32 {
    // Claude: 128K models
    if model.contains("claude-fable-5")
        || model.contains("claude-mythos-5")
        || model.contains("claude-opus-4-8")
        || model.contains("claude-opus-4-7")
        || model.contains("claude-opus-4-6")
    {
        return 128_000;
    }

    // Claude: 64K models
    if model.contains("claude-sonnet-4-6")
        || model.contains("claude-haiku-4-5")
        || model.contains("claude-opus-4-5")
        || model.contains("claude-sonnet-4-5")
    {
        return 64_000;
    }

    // OpenAI GPT-5 family (covers gpt-5, gpt-5.4, gpt-5.5, gpt-5.6, etc.)
    if model.contains("gpt-5") {
        return 128_000;
    }

    // OpenAI o3
    if model.contains("o3") {
        return 100_000;
    }

    // DeepSeek V4 Pro
    if model.contains("deepseek-v4-pro") {
        return 384_000;
    }

    // DeepSeek V4 Flash
    if model.contains("deepseek-v4-flash") {
        return 65_536;
    }

    // DeepSeek R1
    if model.contains("deepseek-r1") {
        return 16_000;
    }

    // Amazon Ergo (128K max output over a 1M token context)
    if is_amazon_ergo_model(model) {
        return 131_072;
    }

    // --- Provider-based fallbacks for unrecognised models ---

    if model.contains("claude") {
        return 128_000;
    }
    if model.contains("gpt") {
        return 128_000;
    }
    if model.contains("deepseek") {
        return 384_000;
    }

    // Global fallback: largest known value
    384_000
}

/// Information about an available model.
#[derive(Clone, Debug)]
pub struct ModelInfo {
    pub id: String,
    pub description: String,
}

/// Options for LLM chat requests.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ChatOptions {
    /// Maximum tokens for the response output. If not set, provider defaults are used.
    pub max_tokens: Option<u32>,
    /// Reasoning effort level (mutually exclusive with `reasoning_budget`).
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Explicit reasoning token budget (mutually exclusive with `reasoning_effort`).
    pub reasoning_budget: Option<u32>,
    /// If true, model uses reasoning internally but doesn't return it in the response.
    pub exclude_reasoning: bool,
    /// TCP connect timeout in seconds. None means use default (30s).
    pub connect_timeout_secs: Option<u64>,
    /// Max seconds between SSE events before stream is considered stalled. None means use default (120s).
    pub request_timeout_secs: Option<u64>,
    /// Max retry attempts for failed LLM requests (0 = no retry). None means use default (3).
    pub max_retries: Option<u32>,
}

// ============================================================================
// Message types
// ============================================================================

/// Message content for LLM conversations.
#[derive(Clone, Debug, Serialize)]
pub enum LLMMessage {
    System(String),
    /// User message with text and/or image content parts.
    /// Custom deserializer handles backward compat: old string format
    /// is automatically wrapped as `vec![ContentPart::Text(s)]`.
    User(Vec<ContentPart>),
    /// Assistant message with optional tool calls.
    Assistant {
        content: String,
        tool_calls: Vec<ToolCall>,
        /// Raw provider response for round-tripping. If present, send this to LLM
        /// instead of reconstructing from other fields.
        raw: Option<serde_json::Value>,
    },
    /// Tool result message. Includes the tool_call_id from the original ToolCall.
    ToolResult {
        tool_call_id: String,
        content: Vec<ContentPart>,
    },
}

impl<'de> Deserialize<'de> for LLMMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de;

        let value = serde_json::Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| de::Error::custom("expected object"))?;

        if obj.len() != 1 {
            return Err(de::Error::custom(format!(
                "expected exactly one key, got {}",
                obj.len()
            )));
        }

        let (key, val) = obj.iter().next().expect("checked len == 1");

        match key.as_str() {
            "System" => {
                let content: String =
                    serde_json::from_value(val.clone()).map_err(de::Error::custom)?;
                Ok(LLMMessage::System(content))
            }
            "User" => {
                if val.is_string() {
                    let s: String =
                        serde_json::from_value(val.clone()).map_err(de::Error::custom)?;
                    Ok(LLMMessage::User(vec![ContentPart::Text(s)]))
                } else if val.is_array() {
                    let parts: Vec<ContentPart> =
                        serde_json::from_value(val.clone()).map_err(de::Error::custom)?;
                    Ok(LLMMessage::User(parts))
                } else {
                    Err(de::Error::custom(format!(
                        "expected string or array for User, got {}",
                        val
                    )))
                }
            }
            "Assistant" => {
                #[derive(Deserialize)]
                struct AssistantInner {
                    content: String,
                    #[serde(default)]
                    tool_calls: Vec<ToolCall>,
                    raw: Option<serde_json::Value>,
                }
                let inner: AssistantInner =
                    serde_json::from_value(val.clone()).map_err(de::Error::custom)?;
                Ok(LLMMessage::Assistant {
                    content: inner.content,
                    tool_calls: inner.tool_calls,
                    raw: inner.raw,
                })
            }
            "ToolResult" => {
                #[derive(Deserialize)]
                struct New {
                    tool_call_id: String,
                    content: Vec<ContentPart>,
                }
                #[derive(Deserialize)]
                struct Old {
                    tool_call_id: String,
                    content: String,
                }

                if let Ok(n) = serde_json::from_value::<New>(val.clone()) {
                    Ok(LLMMessage::ToolResult {
                        tool_call_id: n.tool_call_id,
                        content: n.content,
                    })
                } else {
                    let o: Old = serde_json::from_value(val.clone()).map_err(de::Error::custom)?;
                    Ok(LLMMessage::ToolResult {
                        tool_call_id: o.tool_call_id,
                        content: vec![ContentPart::Text(o.content)],
                    })
                }
            }
            other => Err(de::Error::custom(format!("unknown variant: {other}"))),
        }
    }
}

/// Returns true if all content parts are `ContentPart::Text`.
pub(crate) fn is_all_text(parts: &[ContentPart]) -> bool {
    parts.iter().all(|p| matches!(p, ContentPart::Text(_)))
}

#[derive(Clone, Debug)]
pub enum LLMRole {
    System,
    User,
    Assistant,
    Tool,
}

/// Reason why the model stopped generating.
#[derive(Clone, Debug, PartialEq)]
pub enum StopReason {
    /// Normal completion (Claude: end_turn, OpenAI: stop)
    EndTurn,
    /// Model wants to call one or more tools (Claude: tool_use, OpenAI: tool_calls)
    ToolUse,
    /// Hit the token limit (Claude/OpenAI: max_tokens/length)
    MaxTokens,
}

/// A tool call requested by the model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    /// Unique identifier for this tool call (used to match tool results)
    pub id: String,
    /// Name of the tool to call
    pub name: String,
    /// JSON-encoded arguments for the tool
    pub arguments: String,
}

/// Events emitted by the LLM during streaming response.
#[derive(Clone, Debug)]
pub enum LLMEvent {
    /// Response started. Contains initial token count.
    /// Maps to Claude's message_start or OpenAI's first chunk.
    MessageStart { input_tokens: i32 },

    /// A chunk of text content.
    /// Maps to Claude's text_delta or OpenAI's delta.content.
    TextDelta(String),

    /// A chunk of reasoning/thinking text for streaming display.
    /// Maps to OpenRouter's delta.reasoning_details or delta.reasoning_content.
    ThinkingDelta(String),

    /// Model requests a tool call.
    /// Maps to Claude's tool_use content block or OpenAI's delta.tool_calls.
    ToolCall(ToolCall),

    /// Response completed successfully.
    /// Maps to Claude's message_delta or OpenAI's final chunk with finish_reason.
    MessageEnd {
        stop_reason: StopReason,
        input_tokens: i32,
        output_tokens: i32,
        /// Reasoning tokens used (subset of output_tokens). 0 if not reported.
        reasoning_tokens: i32,
        /// Tokens charged for writing new cache entries (Claude only).
        cache_creation_input_tokens: i32,
        /// Tokens served from cache at reduced rate (Claude only).
        cache_read_input_tokens: i32,
        /// Raw provider response for round-tripping.
        raw: Option<serde_json::Value>,
    },

    /// A tool call block has started streaming (name and id are known, args not yet complete).
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },

    /// A partial JSON fragment of a tool call's arguments.
    ToolCallDelta { index: usize, partial_json: String },

    /// Error occurred during generation.
    /// Maps to Claude's error event or OpenAI error responses.
    Error(String),

    /// The provider rejected the request because a rate limit was reached.
    ///
    /// `reset_at` is `None` when the reset moment could not be determined from
    /// the response or the configured [`RateLimitResetSource`].
    RateLimited {
        message: String,
        reset_at: Option<SystemTime>,
    },
}

pub trait LLM: Send + Sync {
    /// Register tools available for the model to call.
    ///
    /// This method allows implementations to cache tool schemas instead of
    /// regenerating them on every chat call. The tools are stored internally
    /// and used in subsequent `chat` calls.
    ///
    /// # Arguments
    /// - `tools`: List of tools to register
    fn register_tools(&mut self, tools: Vec<Arc<Tool>>);

    /// Send a chat request to the LLM.
    ///
    /// # Arguments
    /// - `model`: Model identifier (e.g., "claude-3-opus", "gpt-4")
    /// - `msgs`: Conversation history using LLMMessage enum
    /// - `options`: Chat options including reasoning configuration
    ///
    /// # Returns
    /// A stream of [`LLMEvent`]s representing the model's response.
    fn chat(
        &self,
        model: &str,
        msgs: &[LLMMessage],
        options: &ChatOptions,
    ) -> Pin<Box<dyn Stream<Item = LLMEvent> + Send>>;

    /// Clone this LLM instance into a new boxed trait object.
    /// Used to create LLM instances for subagent conversations.
    fn clone_box(&self) -> Box<dyn LLM>;

    /// Set the directory where media files (images, PDFs) are stored for this LLM instance.
    ///
    /// Must be called before any `chat` call that may involve media.
    /// Cloned via `clone_box` so subagent clones inherit the setting.
    fn set_media_dir(&mut self, dir: Option<PathBuf>);

    /// Return the list of models available from this provider.
    /// Used to generate the subagent tool description.
    fn available_models(&self) -> Vec<ModelInfo>;

    /// Whether this provider can generate images via [`LLM::generate_image`].
    fn supports_image_generation(&self) -> bool {
        false
    }

    /// Whether this client may block until a provider rate limit resets.
    ///
    /// Only subscription credentials report a reset schedule the conversation
    /// can rely on, so an API-key client keeps the short backoff retry and the
    /// user cancels the turn if a wait is not wanted.
    fn supports_rate_limit_wait(&self) -> bool {
        false
    }

    /// Wait that the session token usage limit requires before a request, or
    /// `None` when the request can go out. `fresh` skips the cache and runs a
    /// lookup unless one is already in flight.
    fn usage_limit_wait(
        &self,
        _fresh: bool,
    ) -> Pin<Box<dyn Future<Output = Option<UsageLimitWait>> + Send>> {
        Box::pin(async { None })
    }

    /// Resolves when the session token usage limit changes. The future
    /// subscribes at call time. Providers without a usage limit source never
    /// resolve.
    fn limit_changed(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(std::future::pending())
    }

    /// Generate a new image or edit existing ones.
    ///
    /// Providers that do not support image generation return an error.
    fn generate_image(
        &self,
        _request: crate::image::ImageRequest,
    ) -> Pin<Box<dyn Future<Output = Result<crate::image::ImageResponse, String>> + Send>> {
        Box::pin(async { Err("image generation is not supported by this provider".into()) })
    }
}
