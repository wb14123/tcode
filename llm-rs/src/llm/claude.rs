//! Claude (Anthropic) Messages API LLM implementation.
//!
//! Uses the Anthropic Messages API with OAuth authentication.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_stream::stream;
use base64::Engine;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio_stream::{Stream, StreamExt};

use super::rate_limit;
use super::sse;
use super::token::{RequestError, send_with_token_renewal};
use super::{
    CLAUDE_CLI_USER_AGENT, ChatOptions, GetTokenFn, LLM, LLMEvent, LLMMessage, ModelInfo,
    RateLimitResetSource, ReasoningEffort, RenewTokenFn, StopReason, TokenProvider, ToolCall,
    UsageLimitWait, is_manual_only_model, model_max_output_tokens,
};
use crate::tool::Tool;

// ============================================================================
// Claude client
// ============================================================================

/// Claude (Anthropic) Messages API client.
pub struct Claude {
    client: Client,
    get_token: GetTokenFn,
    /// Renewal callback for a token that the API rejected with HTTP 401.
    renew_token: Option<RenewTokenFn>,
    base_url: String,
    /// TCP connect timeout for the reqwest client.
    connect_timeout: Option<Duration>,
    /// When true, use OAuth Bearer auth with beta headers.
    /// When false, use x-api-key header.
    use_oauth: bool,
    cached_tool_defs: Option<Vec<ClaudeToolDefinition>>,
    /// Fallback source for the reset moment of a rate limit.
    rate_limit_reset_source: Option<Arc<dyn RateLimitResetSource>>,
    /// Directory for loading media files (images, PDFs) referenced by ContentPart::Media.
    pub media_dir: Option<PathBuf>,
}

impl Claude {
    /// Create a new Claude client with a static API key/token.
    pub fn new(access_token: impl Into<String>) -> Self {
        Self::with_base_url(access_token, "https://api.anthropic.com")
    }

    /// Create a new Claude client with a static token and custom base URL.
    pub fn with_base_url(access_token: impl Into<String>, base_url: impl Into<String>) -> Self {
        let token = access_token.into();
        Self {
            client: Client::builder()
                .connect_timeout(Duration::from_secs(30))
                .build()
                .expect("reqwest Client should always build with standard TLS"),
            get_token: Arc::new(move || {
                let t = token.clone();
                Box::pin(async move { Ok(t) })
            }),
            renew_token: None,
            base_url: base_url.into(),
            connect_timeout: Some(Duration::from_secs(30)),
            use_oauth: false,
            cached_tool_defs: None,
            rate_limit_reset_source: None,
            media_dir: None,
        }
    }

    /// Create a new Claude client with a custom token getter function.
    /// Use this for OAuth tokens with auto-refresh.
    ///
    /// # Example
    /// ```ignore
    /// let manager = TokenManager::load(...);
    /// let get_token: GetTokenFn = Arc::new(move || {
    ///     let m = manager.clone();
    ///     Box::pin(async move { m.get_access_token().await.map_err(|e| e.to_string()) })
    /// });
    /// let claude = Claude::with_get_token(get_token, "https://api.anthropic.com");
    /// ```
    pub fn with_get_token(get_token: GetTokenFn, base_url: impl Into<String>) -> Self {
        Self {
            client: Client::builder()
                .connect_timeout(Duration::from_secs(30))
                .build()
                .expect("reqwest Client should always build with standard TLS"),
            get_token,
            renew_token: None,
            base_url: base_url.into(),
            connect_timeout: Some(Duration::from_secs(30)),
            use_oauth: true,
            cached_tool_defs: None,
            rate_limit_reset_source: None,
            media_dir: None,
        }
    }

    /// Create a new Claude client with a token provider.
    ///
    /// Accepts any cloneable type with an async `get_access_token` method,
    /// wrapping it into the `GetTokenFn` boilerplate automatically.
    ///
    /// # Example
    /// ```ignore
    /// let manager = TokenManager::load(...);
    /// let claude = Claude::with_token_provider(manager, "https://api.anthropic.com");
    /// ```
    pub fn with_token_provider<T>(provider: T, base_url: impl Into<String>) -> Self
    where
        T: TokenProvider + Clone + Send + Sync + 'static,
    {
        let get_provider = provider.clone();
        let get_token: GetTokenFn = Arc::new(move || {
            let p = get_provider.clone();
            Box::pin(async move { p.get_access_token().await })
        });
        let renew_token: RenewTokenFn = Arc::new(move |rejected_token| {
            let p = provider.clone();
            Box::pin(async move { p.renew_access_token(&rejected_token).await })
        });
        Self::with_get_token(get_token, base_url).with_renew_token(renew_token)
    }

    /// Set a custom renewal callback for an access token rejected with HTTP 401.
    pub fn with_renew_token(mut self, renew_token: RenewTokenFn) -> Self {
        self.renew_token = Some(renew_token);
        self
    }

    /// Set the TCP connect timeout for the reqwest HTTP client.
    pub fn with_connect_timeout(mut self, secs: u64) -> Self {
        self.connect_timeout = Some(Duration::from_secs(secs));
        self.client = Client::builder()
            .connect_timeout(self.connect_timeout.unwrap_or(Duration::from_secs(30)))
            .build()
            .expect("reqwest Client should always build with standard TLS");
        self
    }

    /// Install the fallback source used to find the reset moment of a rate limit.
    pub fn with_rate_limit_reset_source(mut self, source: Arc<dyn RateLimitResetSource>) -> Self {
        self.rate_limit_reset_source = Some(source);
        self
    }
}

// ============================================================================
// Request types
// ============================================================================

#[derive(Clone, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    cache_type: &'static str,
}

#[derive(Serialize)]
struct MessagesRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<SystemBlock>>,
    messages: Vec<ClaudeMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ClaudeToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// System prompt content block for Claude API.
#[derive(Serialize)]
pub(super) struct SystemBlock {
    #[serde(rename = "type")]
    block_type: &'static str,
    text: String,
}

/// Claude tool definition (note: uses `input_schema` not `parameters`).
#[derive(Clone, Serialize)]
struct ClaudeToolDefinition {
    name: String,
    description: String,
    input_schema: serde_json::Value,
}

/// Extended thinking configuration for Claude.
#[derive(Serialize)]
struct ThinkingConfig {
    #[serde(rename = "type")]
    thinking_type: &'static str, // "enabled" or "adaptive"
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_tokens: Option<u32>, // None for adaptive models
    display: &'static str, // always "summarized"
}

/// Output configuration for adaptive thinking models.
#[derive(Serialize)]
struct OutputConfig {
    effort: &'static str, // "low", "medium", "high", "xhigh", "max"
}

/// Tool name prefix required for OAuth authentication.
const TOOL_PREFIX: &str = "mcp_";

/// Required system prompt prefix for Claude Code OAuth authentication.
/// Without this prefix, the OAuth token will be rejected with:
/// "This credential is only authorized for use with Claude Code"
const CLAUDE_CODE_SYSTEM_PREFIX: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// Claude message format.
#[derive(Serialize)]
pub(super) struct ClaudeMessage {
    role: &'static str,
    content: ClaudeContent,
}

/// Claude message or tool result content - a string or array of content blocks.
#[derive(Serialize, Deserialize, Clone)]
#[serde(untagged)]
enum ClaudeContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

/// Image source for Claude's image content blocks.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct ImageSource {
    r#type: String, // "base64"
    media_type: String,
    data: String, // base64-encoded
}

/// Document source for Claude's document content blocks (PDFs).
#[derive(Serialize, Deserialize, Clone, Debug)]
struct DocumentSource {
    r#type: String, // "base64"
    media_type: String,
    data: String, // base64-encoded
}

/// Content block types for Claude messages.
#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
enum ContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: ClaudeContent,
    },
    #[serde(rename = "thinking")]
    Thinking { thinking: String, signature: String },
    #[serde(rename = "image")]
    Image { source: ImageSource },
    #[serde(rename = "document")]
    Document { source: DocumentSource },
}

// ============================================================================
// SSE Response types
// ============================================================================

/// Message start event payload.
#[derive(Deserialize, Debug)]
struct MessageStartData {
    message: MessageInfo,
}

#[derive(Deserialize, Debug)]
struct MessageInfo {
    usage: Option<UsageInfo>,
}

#[derive(Deserialize, Debug, Default)]
struct UsageInfo {
    #[serde(default)]
    input_tokens: i32,
    #[serde(default)]
    output_tokens: i32,
    /// Tokens charged for writing new cache entries
    #[serde(default)]
    cache_creation_input_tokens: i32,
    /// Tokens served from cache (charged at ~10% rate)
    #[serde(default)]
    cache_read_input_tokens: i32,
}

/// Content block start event payload.
#[derive(Deserialize, Debug)]
struct ContentBlockStartData {
    index: usize,
    content_block: ContentBlockInfo,
}

#[derive(Deserialize, Debug)]
struct ContentBlockInfo {
    #[serde(rename = "type")]
    block_type: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

/// Content block delta event payload.
#[derive(Deserialize, Debug)]
struct ContentBlockDeltaData {
    index: usize,
    delta: DeltaInfo,
}

#[derive(Deserialize, Debug)]
struct DeltaInfo {
    #[serde(rename = "type")]
    delta_type: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    partial_json: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    signature: Option<String>,
}

/// Message delta event payload.
#[derive(Deserialize, Debug)]
struct MessageDeltaData {
    delta: MessageDeltaInfo,
    usage: Option<UsageInfo>,
}

#[derive(Deserialize, Debug)]
struct MessageDeltaInfo {
    #[serde(default)]
    stop_reason: Option<String>,
}

/// Error event payload.
#[derive(Deserialize, Debug)]
struct ErrorData {
    error: ErrorInfo,
}

#[derive(Deserialize, Debug)]
struct ErrorInfo {
    message: String,
    #[serde(rename = "type", default)]
    error_type: Option<String>,
}

// ============================================================================
// Tool block accumulator
// ============================================================================

/// Tracks tool_use content blocks being built across deltas.
struct ToolBlockAccumulator {
    id: String,
    name: String,
    input_json: String,
}

/// Tracks thinking content blocks being built across deltas.
struct ThinkingBlockAccumulator {
    thinking_text: String,
    signature: String,
}

// ============================================================================
// Helper functions
// ============================================================================

/// Build Claude tool definitions from registered tools.
/// Tool names are prefixed with `mcp_` as required by OAuth authentication.
fn build_claude_tool_defs(tools: &[Arc<Tool>]) -> Option<Vec<ClaudeToolDefinition>> {
    if tools.is_empty() {
        None
    } else {
        Some(
            tools
                .iter()
                .map(|t| ClaudeToolDefinition {
                    // Prefix tool name for OAuth
                    name: format!("{}{}", TOOL_PREFIX, t.name),
                    description: t.description.clone(),
                    input_schema: crate::tool::normalize_schema(&t.param_schema),
                })
                .collect(),
        )
    }
}

/// Strip the mcp_ prefix from a tool name if present.
fn strip_tool_prefix(name: &str) -> String {
    name.strip_prefix(TOOL_PREFIX).unwrap_or(name).to_string()
}

/// Convert LLMMessage list to Claude message format.
/// Returns (system_blocks, messages).
/// The system prompt is prefixed with CLAUDE_CODE_SYSTEM_PREFIX for OAuth authentication.
pub(super) fn convert_messages(
    msgs: &[LLMMessage],
    media_dir: &Option<PathBuf>,
) -> anyhow::Result<(Option<Vec<SystemBlock>>, Vec<ClaudeMessage>)> {
    let mut user_system_prompt: Option<String> = None;
    let mut claude_messages: Vec<ClaudeMessage> = Vec::new();
    let mut previous_was_tool_result = false;

    for msg in msgs {
        // Group only consecutive input tool results, not arbitrary user messages.
        let follows_tool_result = previous_was_tool_result;
        previous_was_tool_result = matches!(msg, LLMMessage::ToolResult { .. });
        match msg {
            LLMMessage::System(content) => {
                // Claude uses top-level system parameter, not a message role
                user_system_prompt = Some(content.clone());
            }
            LLMMessage::User(parts) => {
                let has_image = parts
                    .iter()
                    .any(|p| matches!(p, crate::media::ContentPart::Media(_)));
                if has_image {
                    let media_dir = media_dir
                        .as_ref()
                        .context("Media present in user message but no media_dir configured")?;
                    let mut blocks: Vec<ContentBlock> = Vec::new();
                    for part in parts {
                        match part {
                            crate::media::ContentPart::Text(t) => {
                                blocks.push(ContentBlock::Text { text: t.clone() });
                            }
                            crate::media::ContentPart::Media(media) => {
                                let data = media.get_data(media_dir)?;
                                let encoded =
                                    base64::engine::general_purpose::STANDARD.encode(data);
                                let media_type = media.media_type().to_string();
                                if media_type == "application/pdf" {
                                    blocks.push(ContentBlock::Document {
                                        source: DocumentSource {
                                            r#type: "base64".to_string(),
                                            media_type,
                                            data: encoded,
                                        },
                                    });
                                } else {
                                    blocks.push(ContentBlock::Image {
                                        source: ImageSource {
                                            r#type: "base64".to_string(),
                                            media_type,
                                            data: encoded,
                                        },
                                    });
                                }
                            }
                        }
                    }
                    claude_messages.push(ClaudeMessage {
                        role: "user",
                        content: ClaudeContent::Blocks(blocks),
                    });
                } else {
                    let content: String = parts
                        .iter()
                        .filter_map(|p| match p {
                            crate::media::ContentPart::Text(t) => Some(t.clone()),
                            crate::media::ContentPart::Media(_) => None,
                        })
                        .collect::<Vec<_>>()
                        .join("");
                    claude_messages.push(ClaudeMessage {
                        role: "user",
                        content: ClaudeContent::Text(content),
                    });
                }
            }
            LLMMessage::Assistant {
                content,
                tool_calls,
                raw,
            } => {
                if let Some(raw_value) = raw {
                    // Use raw content blocks if available for round-tripping
                    if let Some(blocks) = raw_value.get("content")
                        && let Ok(mut content_blocks) =
                            serde_json::from_value::<Vec<ContentBlock>>(blocks.clone())
                    {
                        // Ensure tool_use blocks have the mcp_ prefix
                        for block in &mut content_blocks {
                            if let ContentBlock::ToolUse { name, .. } = block
                                && !name.starts_with(TOOL_PREFIX)
                            {
                                *name = format!("{}{}", TOOL_PREFIX, name);
                            }
                        }
                        claude_messages.push(ClaudeMessage {
                            role: "assistant",
                            content: ClaudeContent::Blocks(content_blocks),
                        });
                        continue;
                    }
                }

                // Fallback: reconstruct from fields
                if tool_calls.is_empty() {
                    claude_messages.push(ClaudeMessage {
                        role: "assistant",
                        content: ClaudeContent::Text(content.clone()),
                    });
                } else {
                    // Build content blocks for text + tool_use
                    let mut blocks: Vec<ContentBlock> = Vec::new();
                    if !content.is_empty() {
                        blocks.push(ContentBlock::Text {
                            text: content.clone(),
                        });
                    }
                    for tc in tool_calls {
                        let input: serde_json::Value =
                            serde_json::from_str(&tc.arguments).unwrap_or_default();
                        blocks.push(ContentBlock::ToolUse {
                            id: tc.id.clone(),
                            // Prefix tool name for OAuth
                            name: format!("{}{}", TOOL_PREFIX, tc.name),
                            input,
                        });
                    }
                    claude_messages.push(ClaudeMessage {
                        role: "assistant",
                        content: ClaudeContent::Blocks(blocks),
                    });
                }
            }
            LLMMessage::ToolResult {
                tool_call_id,
                content,
            } => {
                let result_content = if crate::llm::is_all_text(content) {
                    ClaudeContent::Text(crate::media::join_text_parts(content))
                } else {
                    let media_dir = media_dir
                        .as_ref()
                        .context("Media present in tool result but no media_dir configured")?;
                    let mut blocks: Vec<ContentBlock> = Vec::new();
                    for part in content {
                        match part {
                            crate::media::ContentPart::Text(text) => {
                                if !text.is_empty() {
                                    blocks.push(ContentBlock::Text { text: text.clone() });
                                }
                            }
                            crate::media::ContentPart::Media(media) => {
                                let data = media.get_data(media_dir)?;
                                let encoded =
                                    base64::engine::general_purpose::STANDARD.encode(data);
                                let media_type = media.media_type().to_string();
                                if media_type == "application/pdf" {
                                    blocks.push(ContentBlock::Document {
                                        source: DocumentSource {
                                            r#type: "base64".to_string(),
                                            media_type,
                                            data: encoded,
                                        },
                                    });
                                } else {
                                    blocks.push(ContentBlock::Image {
                                        source: ImageSource {
                                            r#type: "base64".to_string(),
                                            media_type,
                                            data: encoded,
                                        },
                                    });
                                }
                            }
                        }
                    }
                    ClaudeContent::Blocks(blocks)
                };
                let tool_result = ContentBlock::ToolResult {
                    tool_use_id: tool_call_id.clone(),
                    content: result_content,
                };
                if follows_tool_result
                    && let Some(ClaudeMessage {
                        role: "user",
                        content: ClaudeContent::Blocks(blocks),
                    }) = claude_messages.last_mut()
                {
                    blocks.push(tool_result);
                } else {
                    claude_messages.push(ClaudeMessage {
                        role: "user",
                        content: ClaudeContent::Blocks(vec![tool_result]),
                    });
                }
            }
        }
    }

    // Build final system blocks with required Claude Code prefix for OAuth
    // Using array format: [{"type": "text", "text": "..."}]
    let mut system_blocks = vec![SystemBlock {
        block_type: "text",
        text: CLAUDE_CODE_SYSTEM_PREFIX.to_string(),
    }];

    if let Some(user_prompt) = user_system_prompt {
        system_blocks.push(SystemBlock {
            block_type: "text",
            text: user_prompt,
        });
    }

    Ok((Some(system_blocks), claude_messages))
}

// ============================================================================
// LLM trait implementation
// ============================================================================

impl LLM for Claude {
    fn register_tools(&mut self, tools: Vec<Arc<Tool>>) {
        self.cached_tool_defs = build_claude_tool_defs(&tools);
    }

    fn clone_box(&self) -> Box<dyn LLM> {
        Box::new(Claude {
            client: self.client.clone(),
            get_token: self.get_token.clone(),
            renew_token: self.renew_token.clone(),
            base_url: self.base_url.clone(),
            connect_timeout: self.connect_timeout,
            use_oauth: self.use_oauth,
            cached_tool_defs: None,
            rate_limit_reset_source: self.rate_limit_reset_source.clone(),
            media_dir: self.media_dir.clone(),
        })
    }

    fn set_media_dir(&mut self, dir: Option<PathBuf>) {
        self.media_dir = dir;
    }

    fn supports_rate_limit_wait(&self) -> bool {
        self.use_oauth
    }

    fn usage_limit_wait(
        &self,
        fresh: bool,
    ) -> Pin<Box<dyn Future<Output = Option<UsageLimitWait>> + Send>> {
        match self.rate_limit_reset_source.as_ref() {
            Some(source) => source.usage_limit_wait(fresh),
            None => Box::pin(async { None }),
        }
    }

    fn limit_changed(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        match self.rate_limit_reset_source.as_ref() {
            Some(source) => source.limit_changed(),
            None => Box::pin(std::future::pending()),
        }
    }

    fn available_models(&self) -> Vec<ModelInfo> {
        vec![
            ModelInfo {
                id: "claude-fable-5".into(),
                description: "Anthropic's most capable widely released model".into(),
            },
            ModelInfo {
                id: "claude-mythos-5".into(),
                description: "Shares Fable 5's capabilities, limited release".into(),
            },
            ModelInfo {
                id: "claude-opus-4-8".into(),
                description: "Most capable, adaptive thinking only".into(),
            },
            ModelInfo {
                id: "claude-opus-4-7".into(),
                description: "Most capable, adaptive thinking only".into(),
            },
            ModelInfo {
                id: "claude-opus-4-6".into(),
                description: "Most capable, best for complex tasks".into(),
            },
            ModelInfo {
                id: "claude-sonnet-4-6".into(),
                description: "Balanced speed and capability".into(),
            },
            ModelInfo {
                id: "claude-haiku-4-5".into(),
                description: "Fast and cost-effective".into(),
            },
        ]
    }

    fn chat(
        &self,
        model: &str,
        msgs: &[LLMMessage],
        options: &ChatOptions,
    ) -> Pin<Box<dyn Stream<Item = LLMEvent> + Send>> {
        let client = self.client.clone();
        let get_token = self.get_token.clone();
        let renew_token = self.renew_token.clone();
        let base_url = self.base_url.clone();
        let use_oauth = self.use_oauth;
        let model = model.to_string();
        let tool_defs = self.cached_tool_defs.clone();
        let rate_limit_reset_source = self.rate_limit_reset_source.clone();

        let media_dir = self.media_dir.clone();

        // Convert messages
        let (system_blocks, messages) = match convert_messages(msgs, &media_dir) {
            Ok(v) => v,
            Err(e) => {
                return Box::pin(stream! {
                    yield LLMEvent::Error(format!("Failed to convert messages: {:#}", e));
                });
            }
        };

        // Capture max_tokens option
        let max_tokens_option = options.max_tokens;

        // Determine effort (default to XHigh) and whether the model supports adaptive mode
        let effort = options
            .reasoning_effort
            .as_ref()
            .unwrap_or(&ReasoningEffort::XHigh);
        let is_manual = is_manual_only_model(&model);

        // Build thinking config and output config based on model capabilities
        let (thinking, output_config) = if !is_manual {
            // Adaptive mode: type="adaptive", no budget_tokens, output_config present
            let thinking = Some(ThinkingConfig {
                thinking_type: "adaptive",
                budget_tokens: None,
                display: "summarized",
            });
            let output_config = Some(OutputConfig {
                effort: effort.as_str(),
            });
            (thinking, output_config)
        } else {
            // Manual mode: type="enabled" with budget_tokens
            let budget = options
                .reasoning_budget
                .unwrap_or_else(|| effort.as_claude_budget());
            let thinking = Some(ThinkingConfig {
                thinking_type: "enabled",
                budget_tokens: Some(budget),
                display: "summarized",
            });
            (thinking, None)
        };

        Box::pin(stream! {
            // Get a valid access token (may trigger refresh if expired)
            let access_token = match get_token().await {
                Ok(token) => token,
                Err(e) => {
                    yield LLMEvent::Error(format!("Failed to get access token: {}", e));
                    return;
                }
            };

            // Calculate max_tokens: must be greater than thinking.budget_tokens if thinking is enabled
            // Use provided max_tokens option, otherwise use defaults
            let max_tokens = if let Some(user_max) = max_tokens_option {
                user_max
            } else if let Some(ref config) = thinking
                && let Some(budget) = config.budget_tokens
            {
                budget + model_max_output_tokens(&model)
            } else {
                model_max_output_tokens(&model)
            };

            let request_body = MessagesRequest {
                model: &model,
                max_tokens,
                system: system_blocks,
                messages,
                stream: true,
                tools: tool_defs,
                thinking,
                output_config,
                cache_control: Some(CacheControl { cache_type: "ephemeral" }),
            };

            let url = if use_oauth {
                // OAuth requires ?beta=true query param
                format!("{}/v1/messages?beta=true", base_url)
            } else {
                format!("{}/v1/messages", base_url)
            };

            let renew_token = if use_oauth { renew_token.as_ref() } else { None };
            let response = match send_with_token_renewal(renew_token, &access_token, |token| {
                let mut req = client
                    .post(&url)
                    .header("anthropic-version", "2023-06-01")
                    .header("Content-Type", "application/json");

                if use_oauth {
                    req = req
                        .header("Authorization", format!("Bearer {}", token))
                        .header("anthropic-beta", "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,fine-grained-tool-streaming-2025-05-14")
                        .header("User-Agent", CLAUDE_CLI_USER_AGENT)
                        .header("x-app", "cli")
                        .header("anthropic-dangerous-direct-browser-access", "true");
                } else {
                    req = req.header("x-api-key", token);
                }

                req.json(&request_body)
            })
            .await
            {
                Ok(response) => response,
                Err(RequestError::Renewal(message)) => {
                    yield LLMEvent::Error(message);
                    return;
                }
                Err(RequestError::Check(sse::CheckError::Http(http)))
                    if http.status == reqwest::StatusCode::TOO_MANY_REQUESTS =>
                {
                    let mut reset_at = rate_limit::claude_reset_at(&http.headers);
                    if reset_at.is_none()
                        && let Some(source) = rate_limit_reset_source.as_ref()
                    {
                        reset_at = source.reset_at().await;
                    }
                    if reset_at.is_none() {
                        rate_limit::log_missing_reset("Claude", &http);
                    }
                    yield LLMEvent::RateLimited {
                        message: rate_limit::error_message(&http),
                        reset_at,
                    };
                    return;
                }
                Err(RequestError::Check(error)) => {
                    yield LLMEvent::Error(error.to_string());
                    return;
                }
            };

            // A rate limit can also surface as an error event after the response
            // was accepted; its headers already describe the reset moment.
            let header_reset = rate_limit::claude_reset_at(response.headers());

            // State for accumulating the response
            let mut input_tokens = 0i32;
            let mut output_tokens = 0i32;
            let mut emitted_start = false;
            let mut stop_reason: Option<StopReason> = None;
            let mut accumulated_content: Vec<ContentBlock> = Vec::new();

            // Track tool_use blocks being built (by index)
            let mut tool_blocks: HashMap<usize, ToolBlockAccumulator> = HashMap::new();

            // Track thinking blocks being built (by index)
            let mut thinking_blocks: HashMap<usize, ThinkingBlockAccumulator> = HashMap::new();
            // Track text blocks being built (by index)
            let mut text_blocks: HashMap<usize, String> = HashMap::new();
            let reasoning_tokens = 0i32;
            let mut cache_creation_input_tokens = 0i32;
            let mut cache_read_input_tokens = 0i32;

            let mut sse_events = sse::sse_stream(response);

            while let Some(event_result) = sse_events.next().await {
                let event = match event_result {
                    Ok(e) => e,
                    Err(e) => {
                        yield LLMEvent::Error(e);
                        return;
                    }
                };

                let event_type = event.event_type.as_deref().unwrap_or("unknown");
                let data = &event.data;

                        match event_type {
                            "message_start" => {
                                if let Ok(parsed) = serde_json::from_str::<MessageStartData>(data) {
                                    if let Some(usage) = parsed.message.usage {
                                        input_tokens = usage.input_tokens;
                                        cache_creation_input_tokens += usage.cache_creation_input_tokens;
                                        cache_read_input_tokens += usage.cache_read_input_tokens;
                                    }
                                    if !emitted_start {
                                        yield LLMEvent::MessageStart { input_tokens };
                                        emitted_start = true;
                                    }
                                }
                            }
                            "content_block_start" => {
                                if let Ok(parsed) = serde_json::from_str::<ContentBlockStartData>(data) {
                                    match parsed.content_block.block_type.as_str() {
                                        "tool_use" => {
                                            // Start tracking a new tool_use block
                                            let id = parsed.content_block.id.unwrap_or_default();
                                            let raw_name = parsed.content_block.name.unwrap_or_default();
                                            let name = strip_tool_prefix(&raw_name);
                                            yield LLMEvent::ToolCallStart {
                                                index: parsed.index,
                                                id: id.clone(),
                                                name: name.clone(),
                                            };
                                            tool_blocks.insert(
                                                parsed.index,
                                                ToolBlockAccumulator {
                                                    id,
                                                    name: raw_name,
                                                    input_json: String::new(),
                                                },
                                            );
                                        }
                                        "text" => {
                                            // Text block started, initial text may be present
                                            let initial = parsed.content_block.text.unwrap_or_default();
                                            if !initial.is_empty() {
                                                yield LLMEvent::TextDelta(initial.clone());
                                            }
                                            text_blocks.insert(parsed.index, initial);
                                        }
                                        "thinking" => {
                                            // Start tracking a new thinking block
                                            thinking_blocks.insert(
                                                parsed.index,
                                                ThinkingBlockAccumulator {
                                                    thinking_text: String::new(),
                                                    signature: String::new(),
                                                },
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            "content_block_delta" => {
                                if let Ok(parsed) = serde_json::from_str::<ContentBlockDeltaData>(data) {
                                    match parsed.delta.delta_type.as_str() {
                                        "text_delta" => {
                                            if let Some(text) = parsed.delta.text
                                                && !text.is_empty()
                                            {
                                                if let Some(acc) = text_blocks.get_mut(&parsed.index) {
                                                    acc.push_str(&text);
                                                } else {
                                                    tracing::warn!("text_delta for unknown block index {}", parsed.index);
                                                }
                                                yield LLMEvent::TextDelta(text);
                                            }
                                        }
                                        "input_json_delta" => {
                                            // Accumulate partial JSON for tool_use input
                                            if let Some(partial) = parsed.delta.partial_json
                                                && let Some(acc) = tool_blocks.get_mut(&parsed.index)
                                            {
                                                acc.input_json.push_str(&partial);
                                                yield LLMEvent::ToolCallDelta {
                                                    index: parsed.index,
                                                    partial_json: partial,
                                                };
                                            }
                                        }
                                        "thinking_delta" => {
                                            // Accumulate thinking text and emit delta
                                            if let Some(thinking) = parsed.delta.thinking {
                                                if let Some(acc) = thinking_blocks.get_mut(&parsed.index) {
                                                    acc.thinking_text.push_str(&thinking);
                                                }
                                                yield LLMEvent::ThinkingDelta(thinking);
                                            }
                                        }
                                        "signature_delta" => {
                                            // Accumulate signature for thinking block
                                            if let Some(sig) = parsed.delta.signature.as_ref()
                                                && let Some(acc) = thinking_blocks.get_mut(&parsed.index)
                                            {
                                                acc.signature.push_str(sig);
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            "content_block_stop" => {
                                // When a content block stops, finalize it
                                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(data)
                                    && let Some(index) = parsed.get("index").and_then(|v| v.as_u64())
                                {
                                    let index = index as usize;
                                    // Check if this was a tool_use block
                                    if let Some(acc) = tool_blocks.remove(&index) {
                                        // Parse the accumulated JSON
                                        let input: serde_json::Value =
                                            serde_json::from_str(&acc.input_json)
                                                .unwrap_or(serde_json::json!({}));

                                        // Store for raw round-tripping
                                        accumulated_content.push(ContentBlock::ToolUse {
                                            id: acc.id.clone(),
                                            name: acc.name.clone(),
                                            input: input.clone(),
                                        });

                                        // Emit the tool call event (strip mcp_ prefix)
                                        yield LLMEvent::ToolCall(ToolCall {
                                            id: acc.id,
                                            name: strip_tool_prefix(&acc.name),
                                            arguments: acc.input_json,
                                        });
                                    } else if let Some(acc) = thinking_blocks.remove(&index) {
                                        // Check if this was a thinking block
                                        // Store for raw round-tripping (with signature for verification)
                                        accumulated_content.push(ContentBlock::Thinking {
                                            thinking: acc.thinking_text,
                                            signature: acc.signature,
                                        });
                                    } else if let Some(text) = text_blocks.remove(&index) {
                                        // Check if this was a text block
                                        if !text.is_empty() {
                                            accumulated_content.push(ContentBlock::Text {
                                                text,
                                            });
                                        }
                                    }
                                }
                            }
                            "message_delta" => {
                                if let Ok(parsed) = serde_json::from_str::<MessageDeltaData>(data) {
                                    if let Some(usage) = parsed.usage {
                                        output_tokens = usage.output_tokens;
                                        cache_creation_input_tokens += usage.cache_creation_input_tokens;
                                        cache_read_input_tokens += usage.cache_read_input_tokens;
                                    }
                                    if let Some(reason) = parsed.delta.stop_reason {
                                        stop_reason = Some(match reason.as_str() {
                                            "end_turn" => StopReason::EndTurn,
                                            "tool_use" => StopReason::ToolUse,
                                            "max_tokens" => StopReason::MaxTokens,
                                            _ => StopReason::EndTurn,
                                        });
                                    }
                                }
                            }
                            "message_stop" => {
                                // Build raw content for round-tripping
                                let mut raw_content = accumulated_content.clone();
                                // Safety fallback: drain any text blocks that never got content_block_stop
                                let mut remaining_text: Vec<_> = text_blocks.drain().collect();
                                remaining_text.sort_by_key(|(idx, _)| *idx);
                                for (_, text) in remaining_text {
                                    if !text.is_empty() {
                                        raw_content.push(ContentBlock::Text { text });
                                    }
                                }

                                let raw = serde_json::json!({
                                    "role": "assistant",
                                    "content": raw_content
                                });

                                yield LLMEvent::MessageEnd {
                                    stop_reason: stop_reason.clone().unwrap_or(StopReason::EndTurn),
                                    input_tokens,
                                    output_tokens,
                                    reasoning_tokens,
                                    cache_creation_input_tokens,
                                    cache_read_input_tokens,
                                    raw: Some(raw),
                                };
                                return;
                            }
                            "ping" => {
                                // Ignore ping events
                            }
                            "error" => {
                                if let Ok(parsed) = serde_json::from_str::<ErrorData>(data) {
                                    let error_type =
                                        parsed.error.error_type.as_deref().unwrap_or_default();
                                    if rate_limit::claude_is_rate_limited_error(error_type) {
                                        let mut reset_at = header_reset.or_else(|| {
                                            rate_limit::claude_legacy_reset_at(
                                                &parsed.error.message,
                                            )
                                        });
                                        if reset_at.is_none()
                                            && let Some(source) = rate_limit_reset_source.as_ref()
                                        {
                                            reset_at = source.reset_at().await;
                                        }
                                        yield LLMEvent::RateLimited {
                                            message: rate_limit::truncate_message(
                                                &parsed.error.message,
                                            ),
                                            reset_at,
                                        };
                                        return;
                                    }
                                    yield LLMEvent::Error(parsed.error.message);
                                    return;
                                }
                            }
                            _ => {
                                // Unknown event type - ignore per API versioning policy
                            }
                        }
            }

            // Stream ended without message_stop (shouldn't happen normally)
            let mut raw_content = accumulated_content;
            let mut remaining_text: Vec<_> = text_blocks.drain().collect();
            remaining_text.sort_by_key(|(idx, _)| *idx);
            for (_, text) in remaining_text {
                if !text.is_empty() {
                    raw_content.push(ContentBlock::Text { text });
                }
            }

            let raw = serde_json::json!({
                "role": "assistant",
                "content": raw_content
            });

            yield LLMEvent::MessageEnd {
                stop_reason: stop_reason.unwrap_or(StopReason::EndTurn),
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cache_creation_input_tokens,
                cache_read_input_tokens,
                raw: Some(raw),
            };
        })
    }
}
