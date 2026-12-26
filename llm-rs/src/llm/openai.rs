//! OpenAI Responses API LLM implementation.
//!
//! Uses the Responses API (`/v1/responses`) for reasoning model support.
//! Uses `reqwest` + `sse.rs` directly (same pattern as Claude/OpenRouter),
//! enabling dynamic OAuth token refresh via `GetTokenFn`.
//!
//! Reasoning is streamed via `ThinkingDelta` events for display but not
//! persisted across turns in stateless mode. For full reasoning persistence,
//! use server-managed mode with `previous_response_id`.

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

use super::openai_common::effort_to_str;
use super::rate_limit;
use super::sse;
use super::token::{RequestError, renew_after_unauthorized, send_with_token_renewal};
use super::{
    ChatOptions, GetTokenFn, LLM, LLMEvent, LLMMessage, ModelInfo, RateLimitResetSource,
    RenewTokenFn, StopReason, TokenProvider, ToolCall, UsageLimitWait,
};
use crate::tool::Tool;
use crate::tool::normalize_schema;

// ============================================================================
// Request types (OpenAI Responses API)
// ============================================================================

#[derive(Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    input: Vec<InputItem>,
    stream: bool,
    /// Must be `false` for the ChatGPT backend proxy. Defaults to `true` on
    /// the standard API, so we always set it explicitly.
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<FunctionToolDef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfig>,
    /// Request encrypted reasoning content so it can be round-tripped in
    /// subsequent turns.  Without this the server cannot reconstruct the
    /// reasoning context from the raw output items we send back.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
}

/// An input item for the Responses API.
/// Can be either a simple message or a structured item (function call, output, etc.).
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum InputItem {
    EasyMessage(EasyInputMessage),
    Item(serde_json::Value),
}

#[derive(Serialize)]
pub(super) struct EasyInputMessage {
    role: &'static str,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<serde_json::Value>,
}

#[derive(Clone, Serialize)]
struct FunctionToolDef {
    r#type: &'static str,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct ReasoningConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

// ============================================================================
// Response / SSE event types (OpenAI Responses API)
// ============================================================================

/// Payload for `response.completed` / `response.failed` / `response.incomplete` events.
#[derive(Deserialize, Debug)]
struct ResponsePayload {
    response: ResponseData,
}

#[derive(Deserialize, Debug)]
struct ResponseData {
    #[serde(default)]
    output: Vec<serde_json::Value>,
    #[serde(default)]
    usage: Option<UsageData>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    error: Option<ResponseError>,
}

#[derive(Deserialize, Debug)]
struct UsageData {
    #[serde(default)]
    input_tokens: i32,
    #[serde(default)]
    output_tokens: i32,
    #[serde(default)]
    input_tokens_details: Option<InputTokensDetails>,
    #[serde(default)]
    output_tokens_details: Option<OutputTokensDetails>,
}

#[derive(Deserialize, Debug, Default)]
struct InputTokensDetails {
    #[serde(default)]
    cached_tokens: i32,
}

#[derive(Deserialize, Debug, Default)]
struct OutputTokensDetails {
    #[serde(default)]
    reasoning_tokens: i32,
}

#[derive(Deserialize, Debug)]
struct ResponseError {
    #[serde(default)]
    message: String,
    #[serde(rename = "type", default)]
    error_type: Option<String>,
    #[serde(default)]
    code: Option<String>,
}

impl ResponseError {
    /// Whether this error reports an exhausted usage limit.
    fn is_usage_limit(&self) -> bool {
        is_usage_limit(self.error_type.as_deref(), self.code.as_deref())
    }
}

/// Payload for `response.output_text.delta` events.
#[derive(Deserialize, Debug)]
struct TextDeltaPayload {
    #[serde(default)]
    delta: String,
}

/// Payload for `response.reasoning_summary_text.delta` and `response.reasoning_text.delta`.
#[derive(Deserialize, Debug)]
struct ReasoningDeltaPayload {
    #[serde(default)]
    delta: String,
}

/// Payload for `response.output_item.done` events.
#[derive(Deserialize, Debug)]
struct OutputItemDonePayload {
    item: serde_json::Value,
}

/// Payload for error events.
#[derive(Deserialize, Debug)]
struct ErrorEventPayload {
    #[serde(default)]
    message: String,
    #[serde(rename = "type", default)]
    error_type: Option<String>,
    #[serde(default)]
    code: Option<String>,
}

impl ErrorEventPayload {
    /// Whether this error reports an exhausted usage limit.
    fn is_usage_limit(&self) -> bool {
        is_usage_limit(self.error_type.as_deref(), self.code.as_deref())
    }
}

/// Whether an error's type or code reports an exhausted usage limit.
fn is_usage_limit(error_type: Option<&str>, code: Option<&str>) -> bool {
    [error_type, code]
        .into_iter()
        .flatten()
        .any(|kind| kind == rate_limit::USAGE_LIMIT_REACHED)
}

// ============================================================================
// OpenAI client (Responses API)
// ============================================================================

/// Default model for Images API requests.
pub const DEFAULT_IMAGE_MODEL: &str = "gpt-image-2";

/// OpenAI LLM client using the Responses API.
///
/// Provides reasoning support:
/// - Reasoning summaries streamed as `ThinkingDelta` events for display
/// - Reasoning tokens tracked separately in usage stats
///
/// Supports both API key and OAuth authentication via `GetTokenFn`.
pub struct OpenAI {
    client: Client,
    get_token: GetTokenFn,
    /// Renewal callback for a token that the API rejected with HTTP 401.
    renew_token: Option<RenewTokenFn>,
    base_url: String,
    /// TCP connect timeout for the reqwest client.
    connect_timeout: Option<Duration>,
    /// ChatGPT account ID for OAuth requests via the ChatGPT backend proxy.
    account_id: Option<String>,
    /// When true, the client authenticates with a subscription (ChatGPT plan)
    /// rather than an API key.
    use_oauth: bool,
    /// Opaque key for server-side prompt caching. Each clone (= each conversation)
    /// gets a fresh UUID so the server can cache prompt prefixes per conversation.
    cache_key: String,
    cached_tools: Option<Vec<FunctionToolDef>>,
    /// Fallback source for the reset moment of a rate limit.
    rate_limit_reset_source: Option<Arc<dyn RateLimitResetSource>>,
    /// Directory for session media files (images, PDFs) referenced by ContentPart::Media.
    pub media_dir: Option<PathBuf>,
    /// Model used for Images API requests (`images/generations`, `images/edits`).
    image_model: String,
}

impl OpenAI {
    /// Create a new OpenAI client with the default API base URL.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_base_url(api_key, "https://api.openai.com/v1")
    }

    /// Create a new OpenAI client with a custom base URL.
    pub fn with_base_url(api_key: impl Into<String>, base_url: impl Into<String>) -> Self {
        let token = api_key.into();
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
            account_id: None,
            use_oauth: false,
            cache_key: uuid::Uuid::new_v4().to_string(),
            cached_tools: None,
            rate_limit_reset_source: None,
            media_dir: None,
            image_model: DEFAULT_IMAGE_MODEL.to_string(),
        }
    }

    /// Create a new OpenAI client with a custom token getter function.
    /// Use this for OAuth tokens with auto-refresh.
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
            account_id: None,
            use_oauth: true,
            cache_key: uuid::Uuid::new_v4().to_string(),
            cached_tools: None,
            rate_limit_reset_source: None,
            media_dir: None,
            image_model: DEFAULT_IMAGE_MODEL.to_string(),
        }
    }

    /// Create a new OpenAI client with a token provider.
    ///
    /// Accepts any cloneable type with an async `get_access_token` method,
    /// wrapping it into the `GetTokenFn` boilerplate automatically.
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

    /// Set the ChatGPT account ID for OAuth requests via the ChatGPT backend proxy.
    pub fn with_account_id(mut self, account_id: Option<String>) -> Self {
        self.account_id = account_id;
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

    /// Set the model used for Images API requests.
    pub fn with_image_model(mut self, model: impl Into<String>) -> Self {
        self.image_model = model.into();
        self
    }

    /// Install the fallback source used to find the reset moment of a rate limit.
    pub fn with_rate_limit_reset_source(mut self, source: Arc<dyn RateLimitResetSource>) -> Self {
        self.rate_limit_reset_source = Some(source);
        self
    }
}

// ============================================================================
// Message conversion: LLMMessage -> InputItem
// ============================================================================

/// Build the raw output array for round-tripping from the `response.completed`
/// (or `response.incomplete`) payload.
///
/// The ChatGPT proxy may return an empty output array.  When that happens we
/// fall back to the items collected from `response.output_item.done` events
/// during streaming — this preserves reasoning, message, **and** function_call
/// items.  When the output array *is* populated (standard API) we still merge
/// in any function_calls that were seen during streaming but missing from the
/// output array (another ChatGPT proxy quirk).
fn build_raw_output(
    response_output: &[serde_json::Value],
    streamed_output_items: &[serde_json::Value],
    saw_function_calls: bool,
) -> Vec<serde_json::Value> {
    // Prefer response.completed.output, but the ChatGPT proxy sometimes
    // returns an empty output array — fall back to streamed output_item.done
    // events in that case.
    let mut output = if response_output.is_empty() && !streamed_output_items.is_empty() {
        streamed_output_items.to_vec()
    } else {
        response_output.to_vec()
    };

    // The ChatGPT proxy may return items in response.completed.output
    // without a "type" field, but streamed output_item.done events always
    // include the full type.  Cross-reference by id to fill in any missing
    // structural fields.
    for item in &mut output {
        if item.get("type").is_none()
            && let Some(id) = item.get("id").and_then(|v| v.as_str())
        {
            for streamed in streamed_output_items {
                if streamed.get("id").and_then(|v| v.as_str()) == Some(id) {
                    if let Some(typ) = streamed.get("type") {
                        item["type"] = typ.clone();
                    }
                    break;
                }
            }
        }
    }

    if saw_function_calls {
        let has_fc_in_output = output
            .iter()
            .any(|item| item.get("type").and_then(|t| t.as_str()) == Some("function_call"));
        if !has_fc_in_output {
            output.extend(
                streamed_output_items
                    .iter()
                    .filter(|item| {
                        item.get("type").and_then(|t| t.as_str()) == Some("function_call")
                    })
                    .cloned(),
            );
        }
    }
    output
}

/// Convert LLM messages into Responses API input items.
/// Returns `(instructions, input_items)` — the system message is extracted
/// as the top-level `instructions` field (required by the ChatGPT backend proxy),
/// and remaining messages become input items.
pub(super) fn convert_messages(
    msgs: &[LLMMessage],
    media_dir: &Option<PathBuf>,
) -> anyhow::Result<(Option<String>, Vec<InputItem>)> {
    let mut items = Vec::new();
    let mut instructions: Option<String> = None;

    for msg in msgs {
        match msg {
            LLMMessage::System(content) => {
                // Use the last system message as instructions.
                // Also include as a developer input item for the standard API.
                instructions = Some(content.clone());
            }
            LLMMessage::User(parts) => {
                let has_image = parts
                    .iter()
                    .any(|p| matches!(p, crate::media::ContentPart::Media(_)));
                if has_image {
                    let media_dir = media_dir
                        .as_ref()
                        .context("Media present in user message but no media_dir configured")?;
                    let mut content: Vec<serde_json::Value> = Vec::new();
                    for part in parts {
                        match part {
                            crate::media::ContentPart::Text(t) => {
                                content.push(serde_json::json!({
                                    "type": "input_text",
                                    "text": t,
                                }));
                            }
                            crate::media::ContentPart::Media(media) => {
                                let data = media.get_data(media_dir)?;
                                let encoded =
                                    base64::engine::general_purpose::STANDARD.encode(data);
                                let media_type = media.media_type();
                                if media_type == "application/pdf" {
                                    content.push(serde_json::json!({
                                        "type": "input_file",
                                        "filename": media.relative_path(),
                                        "file_data": format!("data:application/pdf;base64,{}", encoded),
                                    }));
                                } else {
                                    let data_uri =
                                        format!("data:{};base64,{}", media_type, encoded);
                                    content.push(serde_json::json!({
                                        "type": "input_image",
                                        "image_url": data_uri,
                                    }));
                                }
                            }
                        }
                    }
                    items.push(InputItem::Item(serde_json::json!({
                        "role": "user",
                        "content": content,
                    })));
                } else {
                    let content: String = parts
                        .iter()
                        .filter_map(|p| match p {
                            crate::media::ContentPart::Text(t) => Some(t.clone()),
                            crate::media::ContentPart::Media(_) => None,
                        })
                        .collect::<Vec<_>>()
                        .join("");
                    items.push(InputItem::EasyMessage(EasyInputMessage {
                        role: "user",
                        content,
                        phase: None,
                    }));
                }
            }
            LLMMessage::Assistant {
                content,
                tool_calls,
                raw,
            } => {
                // Prefer the raw output items (preserves reasoning + message pairing
                // exactly as the server returned them).  Fall back to reconstruction
                // from `content`/`tool_calls` when raw is absent **or empty** — the
                // ChatGPT proxy may return an empty output array in response.completed,
                // leaving raw as `Some([])`.
                let raw_items: Option<&Vec<serde_json::Value>> = raw
                    .as_ref()
                    .and_then(|v| v.as_array())
                    .filter(|arr| !arr.is_empty());

                if let Some(arr) = raw_items {
                    for item_json in arr {
                        // Drop server-side image generation items: the tool that
                        // produced them is no longer declared, and each item
                        // carries a full base64 image that must not be replayed.
                        if item_json.get("type").and_then(|t| t.as_str())
                            == Some("image_generation_call")
                        {
                            continue;
                        }
                        items.push(InputItem::Item(item_json.clone()));
                    }
                } else {
                    // Reconstruct from fields (for messages not from OpenAI, or when
                    // the raw output was empty / missing).
                    if !content.is_empty() {
                        items.push(InputItem::EasyMessage(EasyInputMessage {
                            role: "assistant",
                            content: content.clone(),
                            phase: None,
                        }));
                    }
                    for tc in tool_calls {
                        items.push(InputItem::Item(serde_json::json!({
                            "type": "function_call",
                            "call_id": tc.id,
                            "name": tc.name,
                            "arguments": tc.arguments,
                        })));
                    }
                }
            }
            LLMMessage::ToolResult {
                tool_call_id,
                content,
            } => {
                if crate::llm::is_all_text(content) {
                    let output: String = crate::media::join_text_parts(content);
                    items.push(InputItem::Item(serde_json::json!({
                        "type": "function_call_output",
                        "call_id": tool_call_id,
                        "output": output,
                    })));
                } else {
                    let media_dir = media_dir
                        .as_ref()
                        .context("Media present in tool result but no media_dir configured")?;
                    let mut output: Vec<serde_json::Value> = Vec::new();
                    for part in content {
                        match part {
                            crate::media::ContentPart::Text(t) => {
                                output.push(serde_json::json!({
                                    "type": "input_text",
                                    "text": t,
                                }));
                            }
                            crate::media::ContentPart::Media(media) => {
                                let data = media.get_data(media_dir)?;
                                let encoded =
                                    base64::engine::general_purpose::STANDARD.encode(data);
                                let media_type = media.media_type();
                                if media_type == "application/pdf" {
                                    output.push(serde_json::json!({
                                        "type": "input_file",
                                        "filename": media.relative_path(),
                                        "file_data": format!("data:application/pdf;base64,{}", encoded),
                                    }));
                                } else {
                                    let data_uri =
                                        format!("data:{};base64,{}", media_type, encoded);
                                    output.push(serde_json::json!({
                                        "type": "input_image",
                                        "image_url": data_uri,
                                        "detail": "auto",
                                    }));
                                }
                            }
                        }
                    }
                    items.push(InputItem::Item(serde_json::json!({
                        "type": "function_call_output",
                        "call_id": tool_call_id,
                        "output": output,
                    })));
                }
            }
        }
    }

    Ok((instructions, items))
}

// ============================================================================
// LLM trait implementation
// ============================================================================

impl LLM for OpenAI {
    fn register_tools(&mut self, tools: Vec<Arc<Tool>>) {
        self.cached_tools = if tools.is_empty() {
            None
        } else {
            Some(
                tools
                    .iter()
                    .map(|t| FunctionToolDef {
                        r#type: "function",
                        name: t.name.clone(),
                        description: Some(t.description.clone()),
                        parameters: Some(normalize_schema(&t.param_schema)),
                    })
                    .collect(),
            )
        };
    }

    fn clone_box(&self) -> Box<dyn LLM> {
        Box::new(OpenAI {
            client: self.client.clone(),
            get_token: self.get_token.clone(),
            renew_token: self.renew_token.clone(),
            base_url: self.base_url.clone(),
            connect_timeout: self.connect_timeout,
            account_id: self.account_id.clone(),
            use_oauth: self.use_oauth,
            cache_key: uuid::Uuid::new_v4().to_string(),
            cached_tools: None,
            rate_limit_reset_source: self.rate_limit_reset_source.clone(),
            media_dir: self.media_dir.clone(),
            image_model: self.image_model.clone(),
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
                id: "gpt-5.6".into(),
                description: "GPT-5.6 frontier model".into(),
            },
            ModelInfo {
                id: "gpt-5.6-sol".into(),
                description: "GPT-5.6 Sol: frontier reasoning".into(),
            },
            ModelInfo {
                id: "gpt-5.6-terra".into(),
                description: "GPT-5.6 Terra: balanced cost/performance".into(),
            },
            ModelInfo {
                id: "gpt-5.6-luna".into(),
                description: "GPT-5.6 Luna: cost-effective".into(),
            },
            ModelInfo {
                id: "gpt-5.5".into(),
                description: "Flagship GPT-5.5 model".into(),
            },
            ModelInfo {
                id: "gpt-5".into(),
                description: "Most capable OpenAI model".into(),
            },
            ModelInfo {
                id: "gpt-5.4".into(),
                description: "Balanced capability and speed".into(),
            },
            ModelInfo {
                id: "gpt-5-nano".into(),
                description: "Fast and cost-effective".into(),
            },
            ModelInfo {
                id: "o3".into(),
                description: "Reasoning model".into(),
            },
        ]
    }

    fn supports_image_generation(&self) -> bool {
        true
    }

    fn generate_image(
        &self,
        request: crate::image::ImageRequest,
    ) -> Pin<Box<dyn Future<Output = Result<crate::image::ImageResponse, String>> + Send>> {
        let client = self.client.clone();
        let get_token = self.get_token.clone();
        let renew_token = self.renew_token.clone();
        let base_url = self.base_url.clone();
        let account_id = self.account_id.clone();
        let model = self.image_model.clone();

        Box::pin(async move {
            let body = request.to_json_body(&model)?;
            let endpoint = match request {
                crate::image::ImageRequest::Generate(_) => "generations",
                crate::image::ImageRequest::Edit { .. } => "edits",
            };
            let url = format!("{}/images/{}", base_url, endpoint);

            let mut access_token = get_token().await?;
            let mut retried_unauthorized = false;
            loop {
                let mut req = client
                    .post(&url)
                    .header("Authorization", format!("Bearer {}", access_token))
                    .header("Content-Type", "application/json");
                if let Some(ref id) = account_id {
                    req = req.header("ChatGPT-Account-ID", id.as_str());
                }

                let response = req
                    .body(body.clone())
                    .send()
                    .await
                    .map_err(|e| format!("image request failed: {e}"))?;
                let status = response.status();
                let text = response
                    .text()
                    .await
                    .map_err(|e| format!("failed to read image response: {e}"))?;
                if status.is_success() {
                    return crate::image::ImageResponse::from_json(&text);
                }

                let error = format!("image request failed with HTTP {status}: {text}");
                if status == reqwest::StatusCode::UNAUTHORIZED
                    && !retried_unauthorized
                    && let Some(renew) = renew_token.as_ref()
                {
                    match renew_after_unauthorized(renew, &access_token, &error).await {
                        Ok(new_token) => {
                            access_token = new_token;
                            retried_unauthorized = true;
                            continue;
                        }
                        Err(message) => return Err(message),
                    }
                }
                return Err(error);
            }
        })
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
        let account_id = self.account_id.clone();
        let model = model.to_string();
        let media_dir = self.media_dir.clone();
        let rate_limit_reset_source = self.rate_limit_reset_source.clone();
        let (instructions, input_items) = match convert_messages(msgs, &media_dir) {
            Ok(v) => v,
            Err(e) => {
                return Box::pin(stream! {
                    yield LLMEvent::Error(format!("Failed to convert messages: {:#}", e));
                });
            }
        };
        let tools = self.cached_tools.clone();
        let max_output_tokens = options.max_tokens;
        let cache_key = self.cache_key.clone();

        // Build reasoning config
        let reasoning = {
            let has_reasoning =
                options.reasoning_effort.is_some() || options.reasoning_budget.is_some();
            if has_reasoning {
                let effort = options.reasoning_effort.as_ref().map(effort_to_str);
                Some(ReasoningConfig {
                    effort,
                    summary: Some("auto"),
                })
            } else {
                None
            }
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

            // When reasoning is enabled, ask the server to return encrypted
            // reasoning content so we can round-trip it in later turns.
            let include = if reasoning.is_some() {
                vec!["reasoning.encrypted_content".to_string()]
            } else {
                Vec::new()
            };

            let request_body = ResponsesRequest {
                model: &model,
                input: input_items,
                stream: true,
                store: false,
                instructions,
                max_output_tokens,
                tools,
                reasoning,
                include,
                prompt_cache_key: Some(cache_key.clone()),
            };

            let url = format!("{}/responses", base_url);
            let response = match send_with_token_renewal(
                renew_token.as_ref(),
                &access_token,
                |token| {
                    let mut request = client
                        .post(&url)
                        .header("Authorization", format!("Bearer {}", token))
                        .header("Content-Type", "application/json")
                        // Session affinity headers — tell the proxy to route requests
                        // to the same backend server so the prompt cache is reused.
                        .header("x-session-affinity", cache_key.as_str())
                        .header("session_id", cache_key.as_str());
                    if let Some(ref id) = account_id {
                        request = request.header("ChatGPT-Account-ID", id.as_str());
                    }
                    request.json(&request_body)
                },
            )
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
                    let mut reset_at = rate_limit::openai_reset_at(&http.headers, &http.body);
                    if reset_at.is_none()
                        && let Some(source) = rate_limit_reset_source.as_ref()
                    {
                        reset_at = source.reset_at().await;
                    }
                    if reset_at.is_none() {
                        rate_limit::log_missing_reset("OpenAI", &http);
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

            // A usage limit can also surface as an in-stream failure; the headers
            // of the accepted response describe the reset moment.
            let response_headers = response.headers().clone();

            let mut emitted_start = false;
            let mut tool_call_counter: usize = 0;
            let mut saw_function_calls = false;
            // Collect ALL raw output items from output_item.done events
            // (reasoning, message, function_call, etc.).  The ChatGPT proxy
            // may return an empty output array in response.completed, so we
            // use these streamed items as a fallback for round-tripping.
            let mut streamed_output_items: Vec<serde_json::Value> = Vec::new();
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
                    // Response created — emit MessageStart
                    "response.created" if !emitted_start => {
                        yield LLMEvent::MessageStart { input_tokens: 0 };
                        emitted_start = true;
                    }

                    // Text delta
                    "response.output_text.delta" => {
                        if !emitted_start {
                            yield LLMEvent::MessageStart { input_tokens: 0 };
                            emitted_start = true;
                        }
                        if let Ok(parsed) = serde_json::from_str::<TextDeltaPayload>(data)
                            && !parsed.delta.is_empty()
                        {
                            yield LLMEvent::TextDelta(parsed.delta);
                        }
                    }

                    // Reasoning summary text delta → ThinkingDelta
                    "response.reasoning_summary_text.delta" => {
                        if !emitted_start {
                            yield LLMEvent::MessageStart { input_tokens: 0 };
                            emitted_start = true;
                        }
                        if let Ok(parsed) = serde_json::from_str::<ReasoningDeltaPayload>(data)
                            && !parsed.delta.is_empty()
                        {
                            yield LLMEvent::ThinkingDelta(parsed.delta);
                        }
                    }

                    // Reasoning text delta (raw reasoning) → ThinkingDelta
                    "response.reasoning_text.delta" => {
                        if !emitted_start {
                            yield LLMEvent::MessageStart { input_tokens: 0 };
                            emitted_start = true;
                        }
                        if let Ok(parsed) = serde_json::from_str::<ReasoningDeltaPayload>(data)
                            && !parsed.delta.is_empty()
                        {
                            yield LLMEvent::ThinkingDelta(parsed.delta);
                        }
                    }

                    // Output item done — collect for round-tripping and emit
                    // streaming events for function calls
                    "response.output_item.done" => {
                        if let Ok(parsed) = serde_json::from_str::<OutputItemDonePayload>(data) {
                            // Move the item into the collection first, then
                            // borrow from the vec to extract fields — avoids a
                            // deep clone of potentially large reasoning items.
                            streamed_output_items.push(parsed.item);
                            let item = streamed_output_items.last().expect("just pushed");
                            let item_type = item.get("type").and_then(|t| t.as_str());

                            if item_type == Some("function_call") {
                                saw_function_calls = true;
                                let call_id = item.get("call_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let name = item.get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let arguments = item.get("arguments")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default()
                                    .to_string();

                                // Emit streaming events for the UI (conversation layer
                                // uses ToolCallStart/ToolCallDelta to broadcast to display).
                                let tc_index = tool_call_counter;
                                tool_call_counter += 1;
                                yield LLMEvent::ToolCallStart {
                                    index: tc_index,
                                    id: call_id.clone(),
                                    name: name.clone(),
                                };
                                yield LLMEvent::ToolCallDelta {
                                    index: tc_index,
                                    partial_json: arguments.clone(),
                                };

                                // Emit the complete tool call (conversation layer
                                // uses this to build the pending_tool_calls list).
                                yield LLMEvent::ToolCall(ToolCall {
                                    id: call_id,
                                    name,
                                    arguments,
                                });
                            }
                        }
                    }

                    // Response completed — emit MessageEnd with usage
                    "response.completed" => {
                        if let Ok(parsed) = serde_json::from_str::<ResponsePayload>(data) {
                            let resp = parsed.response;

                            let output = build_raw_output(
                                &resp.output,
                                &streamed_output_items,
                                saw_function_calls,
                            );
                            let raw_output = serde_json::Value::Array(output);

                            let (input_tokens, output_tokens, reasoning_tokens, cached_tokens) =
                                extract_usage(&resp.usage);

                            // Determine stop reason — check both the response.completed
                            // output array AND function calls seen during streaming
                            // (the ChatGPT proxy may not include them in the output array).
                            let has_function_calls = saw_function_calls
                                || resp.output.iter().any(|item| {
                                    item.get("type").and_then(|t| t.as_str()) == Some("function_call")
                                });

                            let stop_reason = match resp.status.as_deref() {
                                _ if has_function_calls => StopReason::ToolUse,
                                Some("completed") => StopReason::EndTurn,
                                _ => StopReason::EndTurn,
                            };

                            if !emitted_start {
                                yield LLMEvent::MessageStart { input_tokens: 0 };
                            }
                            yield LLMEvent::MessageEnd {
                                stop_reason,
                                input_tokens,
                                output_tokens,
                                reasoning_tokens,
                                cache_creation_input_tokens: 0,
                                cache_read_input_tokens: cached_tokens,
                                raw: Some(raw_output),
                            };
                            return;
                        } else {
                            tracing::warn!("Failed to parse response.completed event: {}", data);
                            yield LLMEvent::Error(
                                "Failed to parse response.completed event".to_string(),
                            );
                            return;
                        }
                    }

                    // Response failed
                    "response.failed" => {
                        if !emitted_start {
                            yield LLMEvent::MessageStart { input_tokens: 0 };
                        }
                        if let Ok(parsed) = serde_json::from_str::<ResponsePayload>(data) {
                            let error = parsed.response.error;
                            let usage_limited = error
                                .as_ref()
                                .is_some_and(ResponseError::is_usage_limit);
                            let msg = error
                                .map(|err| err.message)
                                .unwrap_or_else(|| "Unknown error".to_string());
                            if usage_limited {
                                let mut reset_at =
                                    rate_limit::openai_reset_at(&response_headers, data);
                                if reset_at.is_none()
                                    && let Some(source) = rate_limit_reset_source.as_ref()
                                {
                                    reset_at = source.reset_at().await;
                                }
                                yield LLMEvent::RateLimited {
                                    message: rate_limit::truncate_message(&msg),
                                    reset_at,
                                };
                                return;
                            }
                            yield LLMEvent::Error(format!("Response failed: {}", msg));
                        } else {
                            yield LLMEvent::Error(format!("Response failed: {}", data));
                        }
                        return;
                    }

                    // Response incomplete
                    "response.incomplete" => {
                        if let Ok(parsed) = serde_json::from_str::<ResponsePayload>(data) {
                            let resp = parsed.response;

                            let output = build_raw_output(
                                &resp.output,
                                &streamed_output_items,
                                saw_function_calls,
                            );
                            let raw_output = serde_json::Value::Array(output);

                            let (input_tokens, output_tokens, reasoning_tokens, cached_tokens) =
                                extract_usage(&resp.usage);

                            let has_function_calls = saw_function_calls
                                || resp.output.iter().any(|item| {
                                    item.get("type").and_then(|t| t.as_str()) == Some("function_call")
                                });

                            let stop_reason = if has_function_calls {
                                StopReason::ToolUse
                            } else {
                                StopReason::MaxTokens
                            };

                            if !emitted_start {
                                yield LLMEvent::MessageStart { input_tokens: 0 };
                            }
                            yield LLMEvent::MessageEnd {
                                stop_reason,
                                input_tokens,
                                output_tokens,
                                reasoning_tokens,
                                cache_creation_input_tokens: 0,
                                cache_read_input_tokens: cached_tokens,
                                raw: Some(raw_output),
                            };
                            return;
                        } else {
                            tracing::warn!("Failed to parse response.incomplete event: {}", data);
                            yield LLMEvent::Error(
                                "Failed to parse response.incomplete event".to_string(),
                            );
                            return;
                        }
                    }

                    // Error event
                    "error" => {
                        if let Ok(parsed) = serde_json::from_str::<ErrorEventPayload>(data) {
                            if parsed.is_usage_limit() {
                                let mut reset_at =
                                    rate_limit::openai_reset_at(&response_headers, data);
                                if reset_at.is_none()
                                    && let Some(source) = rate_limit_reset_source.as_ref()
                                {
                                    reset_at = source.reset_at().await;
                                }
                                yield LLMEvent::RateLimited {
                                    message: rate_limit::truncate_message(&parsed.message),
                                    reset_at,
                                };
                                return;
                            }
                            yield LLMEvent::Error(format!("API error: {}", parsed.message));
                        } else {
                            yield LLMEvent::Error(format!("API error: {}", data));
                        }
                        return;
                    }

                    // All other events — ignore
                    _ => {}
                }
            }

            // Stream ended without a terminal event — shouldn't happen but handle gracefully
            if emitted_start {
                yield LLMEvent::MessageEnd {
                    stop_reason: StopReason::EndTurn,
                    input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    raw: None,
                };
            }
        })
    }
}

/// Extract (input_tokens, output_tokens, reasoning_tokens, cached_tokens) from optional usage data.
///
/// OpenAI's `input_tokens` includes cached tokens, but our `LLMEvent::MessageEnd`
/// convention (matching Anthropic) treats `input_tokens` and `cache_read_input_tokens`
/// as additive. So we subtract cached from input here.
fn extract_usage(usage: &Option<UsageData>) -> (i32, i32, i32, i32) {
    if let Some(usage) = usage {
        let reasoning = usage
            .output_tokens_details
            .as_ref()
            .map(|d| d.reasoning_tokens)
            .unwrap_or(0);
        let cached = usage
            .input_tokens_details
            .as_ref()
            .map(|d| d.cached_tokens)
            .unwrap_or(0);
        // Subtract cached from input so input + cached = total (Anthropic convention).
        (
            usage.input_tokens - cached,
            usage.output_tokens,
            reasoning,
            cached,
        )
    } else {
        (0, 0, 0, 0)
    }
}
