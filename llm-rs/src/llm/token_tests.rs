//! Mock HTTP server tests for HTTP 401 token renewal and retry.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_stream::{Stream, StreamExt};

use super::{
    ChatOptions, Claude, GetTokenFn, LLM, LLMEvent, LLMMessage, OpenAI, RenewTokenFn, TokenProvider,
};
use crate::image::{ImageParams, ImageRequest};
use crate::media::ContentPart;

const CLAUDE_SSE: &str = concat!(
    "event: message_start\n",
    "data: {\"message\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":0}}}\n",
    "\n",
    "event: content_block_start\n",
    "data: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n",
    "\n",
    "event: content_block_delta\n",
    "data: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n",
    "\n",
    "event: content_block_stop\n",
    "data: {\"index\":0}\n",
    "\n",
    "event: message_delta\n",
    "data: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n",
    "\n",
    "event: message_stop\n",
    "data: {}\n",
    "\n",
);

const OPENAI_SSE: &str = concat!(
    "event: response.created\n",
    "data: {\"response\":{}}\n",
    "\n",
    "event: response.output_text.delta\n",
    "data: {\"delta\":\"hello\"}\n",
    "\n",
    "event: response.completed\n",
    "data: {\"response\":{\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":2},\"status\":\"completed\"}}\n",
    "\n",
);

const IMAGE_JSON: &str = r#"{"data":[{"b64_json":"aGVsbG8="}],"output_format":"png"}"#;
const UNAUTHORIZED_BODY: &str = r#"{"error":{"message":"token reused"}}"#;
const FIRST_401_BODY: &str = r#"{"error":{"message":"first rejection"}}"#;
const SECOND_401_BODY: &str = r#"{"error":{"message":"second rejection"}}"#;

/// One scripted response from the mock server.
struct MockResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: String,
}

impl MockResponse {
    fn json(status: u16, reason: &'static str, body: &str) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json",
            body: body.to_string(),
        }
    }

    fn json_ok(body: &str) -> Self {
        Self::json(200, "OK", body)
    }

    fn unauthorized(body: &str) -> Self {
        Self::json(401, "Unauthorized", body)
    }

    fn too_many_requests(body: &str) -> Self {
        Self::json(429, "Too Many Requests", body)
    }

    fn server_error(body: &str) -> Self {
        Self::json(500, "Internal Server Error", body)
    }

    fn sse(body: &str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/event-stream",
            body: body.to_string(),
        }
    }
}

/// One request received by the mock server.
#[derive(Clone, Debug)]
struct RecordedRequest {
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(key, value)| (key == name).then_some(value.as_str()))
    }

    /// All headers except `skip`, sorted for a stable comparison.
    fn headers_except(&self, skip: &str) -> Vec<(String, String)> {
        let mut headers: Vec<_> = self
            .headers
            .iter()
            .filter(|(key, _)| key != skip)
            .cloned()
            .collect();
        headers.sort();
        headers
    }
}

/// Local HTTP server that serves scripted responses and records each request.
struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    task: JoinHandle<()>,
}

impl MockServer {
    async fn start(responses: Vec<MockResponse>) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let task = tokio::spawn(async move {
            let mut responses = responses.into_iter();
            loop {
                let Ok((stream, _peer)) = listener.accept().await else {
                    break;
                };
                let response = responses.next().unwrap_or_else(|| {
                    MockResponse::json(
                        500,
                        "Internal Server Error",
                        r#"{"error":"unexpected request"}"#,
                    )
                });
                if let Err(error) = handle_connection(stream, &response, &recorded).await {
                    tracing::warn!(%error, "Mock HTTP server connection failed");
                }
            }
        });
        Ok(Self {
            base_url: format!("http://{addr}"),
            requests,
            task,
        })
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_connection(
    stream: TcpStream,
    response: &MockResponse,
    requests: &Arc<Mutex<Vec<RecordedRequest>>>,
) -> anyhow::Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let request = read_request(&mut reader).await?;
    requests.lock().push(request);

    let bytes = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.status,
        response.reason,
        response.content_type,
        response.body.len(),
        response.body
    );
    writer.write_all(bytes.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_request(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
) -> anyhow::Result<RecordedRequest> {
    const HEADER_END: &[u8] = b"\r\n\r\n";
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = reader.read(&mut chunk).await?;
        anyhow::ensure!(
            read > 0,
            "connection closed before the request headers ended"
        );
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer
            .windows(HEADER_END.len())
            .position(|window| window == HEADER_END)
        {
            break position + HEADER_END.len();
        }
    };

    let (path, headers, content_length) = {
        let header_text = std::str::from_utf8(&buffer[..header_end])?;
        let mut lines = header_text.split("\r\n");
        let path = lines
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if name == "content-length" {
                content_length = value.parse()?;
            }
            headers.push((name, value));
        }
        (path, headers, content_length)
    };

    let body_end = header_end + content_length;
    while buffer.len() < body_end {
        let read = reader.read(&mut chunk).await?;
        anyhow::ensure!(read > 0, "connection closed before the request body ended");
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body = std::str::from_utf8(&buffer[header_end..body_end])?.to_string();

    Ok(RecordedRequest {
        path,
        headers,
        body,
    })
}

/// Scripted renewal result for a rejected token.
type RenewBehavior = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// Token provider fixture with a scripted renewal result.
#[derive(Clone)]
struct MockProvider {
    access_token: String,
    renew_calls: Arc<Mutex<Vec<String>>>,
    renew: RenewBehavior,
}

impl MockProvider {
    fn new(
        access_token: &str,
        renew: impl Fn(&str) -> Result<String, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            access_token: access_token.to_string(),
            renew_calls: Arc::new(Mutex::new(Vec::new())),
            renew: Arc::new(renew),
        }
    }

    fn renew_calls(&self) -> Vec<String> {
        self.renew_calls.lock().clone()
    }
}

impl TokenProvider for MockProvider {
    fn get_access_token(&self) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
        let token = self.access_token.clone();
        Box::pin(async move { Ok(token) })
    }

    fn renew_access_token(
        &self,
        rejected_token: &str,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
        self.renew_calls.lock().push(rejected_token.to_string());
        let result = (self.renew)(rejected_token);
        Box::pin(async move { result })
    }
}

fn static_token(token: &str) -> GetTokenFn {
    let token = token.to_string();
    Arc::new(move || {
        let token = token.clone();
        Box::pin(async move { Ok(token) })
    })
}

fn messages(text: &str) -> Vec<LLMMessage> {
    vec![LLMMessage::User(vec![ContentPart::Text(text.to_string())])]
}

async fn collect_events(mut stream: Pin<Box<dyn Stream<Item = LLMEvent> + Send>>) -> Vec<LLMEvent> {
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event);
    }
    events
}

fn error_messages(events: &[LLMEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            LLMEvent::Error(message) => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

fn has_message_end(events: &[LLMEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, LLMEvent::MessageEnd { .. }))
}

/// Assert the second attempt changed only the Authorization header.
fn assert_same_request_without_authorization(requests: &[RecordedRequest]) -> anyhow::Result<()> {
    anyhow::ensure!(requests.len() == 2, "expected two requests");
    assert_eq!(requests[0].body, requests[1].body);
    assert_eq!(
        requests[0].headers_except("authorization"),
        requests[1].headers_except("authorization")
    );
    Ok(())
}

// ============================================================================
// Claude chat
// ============================================================================

#[tokio::test]
async fn claude_chat_retries_once_after_401() -> anyhow::Result<()> {
    let server = MockServer::start(vec![
        MockResponse::unauthorized(UNAUTHORIZED_BODY),
        MockResponse::sse(CLAUDE_SSE),
    ])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let claude = Claude::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(claude.chat("claude-fable-5", &messages("hi"), &ChatOptions::default()))
            .await;

    anyhow::ensure!(has_message_end(&events), "expected a successful stream");
    anyhow::ensure!(
        error_messages(&events).is_empty(),
        "unexpected error event: {:?}",
        error_messages(&events)
    );
    let requests = server.requests();
    assert_same_request_without_authorization(&requests)?;
    assert_eq!(requests[0].path, "/v1/messages?beta=true");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer token-old")
    );
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer token-new")
    );
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn claude_chat_reports_renewal_error() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::unauthorized(UNAUTHORIZED_BODY)]).await?;
    let provider = MockProvider::new("token-old", |_| Err("refresh failed".to_string()));
    let claude = Claude::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(claude.chat("claude-fable-5", &messages("hi"), &ChatOptions::default()))
            .await;

    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].contains("refresh failed") && errors[0].contains("401"),
        "error lacks renewal detail: {}",
        errors[0]
    );
    anyhow::ensure!(
        errors[0].contains(UNAUTHORIZED_BODY),
        "error lacks the original 401 body: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn claude_chat_reports_same_token_renewal() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::unauthorized(UNAUTHORIZED_BODY)]).await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-old".to_string()));
    let claude = Claude::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(claude.chat("claude-fable-5", &messages("hi"), &ChatOptions::default()))
            .await;

    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].contains("same access token"),
        "error lacks the same-token note: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn claude_chat_stops_when_retry_is_also_401() -> anyhow::Result<()> {
    let server = MockServer::start(vec![
        MockResponse::unauthorized(FIRST_401_BODY),
        MockResponse::unauthorized(SECOND_401_BODY),
    ])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let claude = Claude::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(claude.chat("claude-fable-5", &messages("hi"), &ChatOptions::default()))
            .await;

    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].contains(SECOND_401_BODY),
        "error lacks the second 401 body: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 2);
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn claude_chat_without_renewal_callback_keeps_error() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::unauthorized(UNAUTHORIZED_BODY)]).await?;
    let claude = Claude::with_get_token(static_token("token-old"), server.base_url.clone());

    let events =
        collect_events(claude.chat("claude-fable-5", &messages("hi"), &ChatOptions::default()))
            .await;

    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].starts_with("API error 401") && errors[0].contains(UNAUTHORIZED_BODY),
        "unexpected error: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 1);
    Ok(())
}

#[tokio::test]
async fn claude_chat_uses_custom_renewal_callback() -> anyhow::Result<()> {
    let server = MockServer::start(vec![
        MockResponse::unauthorized(UNAUTHORIZED_BODY),
        MockResponse::sse(CLAUDE_SSE),
    ])
    .await?;
    let rejected_tokens = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&rejected_tokens);
    let renew: RenewTokenFn = Arc::new(move |token| {
        captured.lock().push(token);
        Box::pin(async { Ok("token-new".to_string()) })
    });
    let claude = Claude::with_get_token(static_token("token-old"), server.base_url.clone())
        .with_renew_token(renew);

    let events =
        collect_events(claude.chat("claude-fable-5", &messages("hi"), &ChatOptions::default()))
            .await;

    anyhow::ensure!(has_message_end(&events), "expected a successful stream");
    let requests = server.requests();
    assert_same_request_without_authorization(&requests)?;
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer token-new")
    );
    assert_eq!(rejected_tokens.lock().as_slice(), ["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn claude_api_key_mode_does_not_renew_on_401() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::unauthorized(UNAUTHORIZED_BODY)]).await?;
    let renew_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&renew_calls);
    let renew: RenewTokenFn = Arc::new(move |_| {
        calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok("token-new".to_string()) })
    });
    let claude =
        Claude::with_base_url("token-old", server.base_url.clone()).with_renew_token(renew);

    let events =
        collect_events(claude.chat("claude-fable-5", &messages("hi"), &ChatOptions::default()))
            .await;

    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].starts_with("API error 401") && errors[0].contains(UNAUTHORIZED_BODY),
        "unexpected error: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(renew_calls.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn claude_chat_rate_limit_and_server_error_do_not_renew() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::too_many_requests(
        r#"{"error":{"message":"slow down"}}"#,
    )])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let claude = Claude::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(claude.chat("claude-fable-5", &messages("hi"), &ChatOptions::default()))
            .await;
    anyhow::ensure!(
        events
            .iter()
            .any(|event| matches!(event, LLMEvent::RateLimited { .. })),
        "expected a rate-limit event"
    );
    assert_eq!(server.requests().len(), 1);
    anyhow::ensure!(
        provider.renew_calls().is_empty(),
        "rate limit must not call renewal"
    );

    let server = MockServer::start(vec![MockResponse::server_error(
        r#"{"error":{"message":"broken"}}"#,
    )])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let claude = Claude::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(claude.chat("claude-fable-5", &messages("hi"), &ChatOptions::default()))
            .await;
    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].starts_with("API error 500"),
        "unexpected error: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 1);
    anyhow::ensure!(
        provider.renew_calls().is_empty(),
        "server error must not call renewal"
    );
    Ok(())
}

// ============================================================================
// OpenAI chat
// ============================================================================

#[tokio::test]
async fn openai_chat_retries_once_after_401() -> anyhow::Result<()> {
    let server = MockServer::start(vec![
        MockResponse::unauthorized(UNAUTHORIZED_BODY),
        MockResponse::sse(OPENAI_SSE),
    ])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(openai.chat("gpt-5.6", &messages("hi"), &ChatOptions::default())).await;

    anyhow::ensure!(has_message_end(&events), "expected a successful stream");
    anyhow::ensure!(
        error_messages(&events).is_empty(),
        "unexpected error event: {:?}",
        error_messages(&events)
    );
    let requests = server.requests();
    assert_same_request_without_authorization(&requests)?;
    assert_eq!(requests[0].path, "/responses");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer token-old")
    );
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer token-new")
    );
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn openai_chat_reports_renewal_error() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::unauthorized(UNAUTHORIZED_BODY)]).await?;
    let provider = MockProvider::new("token-old", |_| Err("refresh failed".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(openai.chat("gpt-5.6", &messages("hi"), &ChatOptions::default())).await;

    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].contains("refresh failed")
            && errors[0].contains("401")
            && errors[0].contains(UNAUTHORIZED_BODY),
        "error lacks renewal detail: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn openai_chat_reports_same_token_renewal() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::unauthorized(UNAUTHORIZED_BODY)]).await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-old".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(openai.chat("gpt-5.6", &messages("hi"), &ChatOptions::default())).await;

    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].contains("same access token"),
        "error lacks the same-token note: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn openai_chat_stops_when_retry_is_also_401() -> anyhow::Result<()> {
    let server = MockServer::start(vec![
        MockResponse::unauthorized(FIRST_401_BODY),
        MockResponse::unauthorized(SECOND_401_BODY),
    ])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(openai.chat("gpt-5.6", &messages("hi"), &ChatOptions::default())).await;

    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].contains(SECOND_401_BODY),
        "error lacks the second 401 body: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 2);
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn openai_chat_without_renewal_callback_keeps_error() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::unauthorized(UNAUTHORIZED_BODY)]).await?;
    let openai = OpenAI::with_get_token(static_token("token-old"), server.base_url.clone());

    let events =
        collect_events(openai.chat("gpt-5.6", &messages("hi"), &ChatOptions::default())).await;

    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].starts_with("API error 401") && errors[0].contains(UNAUTHORIZED_BODY),
        "unexpected error: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 1);
    Ok(())
}

#[tokio::test]
async fn openai_chat_rate_limit_and_server_error_do_not_renew() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::too_many_requests(
        r#"{"error":{"message":"slow down"}}"#,
    )])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(openai.chat("gpt-5.6", &messages("hi"), &ChatOptions::default())).await;
    anyhow::ensure!(
        events
            .iter()
            .any(|event| matches!(event, LLMEvent::RateLimited { .. })),
        "expected a rate-limit event"
    );
    assert_eq!(server.requests().len(), 1);
    anyhow::ensure!(
        provider.renew_calls().is_empty(),
        "rate limit must not call renewal"
    );

    let server = MockServer::start(vec![MockResponse::server_error(
        r#"{"error":{"message":"broken"}}"#,
    )])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone());

    let events =
        collect_events(openai.chat("gpt-5.6", &messages("hi"), &ChatOptions::default())).await;
    let errors = error_messages(&events);
    anyhow::ensure!(errors.len() == 1, "expected one error event");
    anyhow::ensure!(
        errors[0].starts_with("API error 500"),
        "unexpected error: {}",
        errors[0]
    );
    assert_eq!(server.requests().len(), 1);
    anyhow::ensure!(
        provider.renew_calls().is_empty(),
        "server error must not call renewal"
    );
    Ok(())
}

// ============================================================================
// OpenAI image generation
// ============================================================================

fn image_request() -> ImageRequest {
    ImageRequest::Generate(ImageParams {
        prompt: "a cat".to_string(),
        n: None,
        size: None,
        quality: None,
        background: "opaque".to_string(),
        output_format: None,
    })
}

#[tokio::test]
async fn openai_generate_image_retries_once_after_401() -> anyhow::Result<()> {
    let server = MockServer::start(vec![
        MockResponse::unauthorized(UNAUTHORIZED_BODY),
        MockResponse::json_ok(IMAGE_JSON),
    ])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone())
        .with_account_id(Some("account-1".to_string()));

    let response = openai
        .generate_image(image_request())
        .await
        .map_err(anyhow::Error::msg)?;

    assert_eq!(response.images, vec!["aGVsbG8=".to_string()]);
    let requests = server.requests();
    assert_same_request_without_authorization(&requests)?;
    assert_eq!(requests[0].path, "/images/generations");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer token-old")
    );
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer token-new")
    );
    assert_eq!(requests[0].header("chatgpt-account-id"), Some("account-1"));
    assert_eq!(requests[1].header("chatgpt-account-id"), Some("account-1"));
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn openai_generate_image_reports_renewal_error() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::unauthorized(UNAUTHORIZED_BODY)]).await?;
    let provider = MockProvider::new("token-old", |_| Err("refresh failed".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone());

    let error = openai
        .generate_image(image_request())
        .await
        .expect_err("renewal failure must return an error");

    anyhow::ensure!(
        error.starts_with("image request failed with HTTP 401")
            && error.contains(UNAUTHORIZED_BODY)
            && error.contains("refresh failed"),
        "unexpected error: {error}"
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn openai_generate_image_without_renewal_callback_keeps_error() -> anyhow::Result<()> {
    let server = MockServer::start(vec![MockResponse::unauthorized(UNAUTHORIZED_BODY)]).await?;
    let openai = OpenAI::with_get_token(static_token("token-old"), server.base_url.clone());

    let error = openai
        .generate_image(image_request())
        .await
        .expect_err("401 must return an error without a renewal callback");

    anyhow::ensure!(
        error.starts_with("image request failed with HTTP 401")
            && error.contains(UNAUTHORIZED_BODY),
        "unexpected error: {error}"
    );
    assert_eq!(server.requests().len(), 1);
    Ok(())
}

#[tokio::test]
async fn openai_generate_image_stops_when_retry_is_also_401() -> anyhow::Result<()> {
    let server = MockServer::start(vec![
        MockResponse::unauthorized(FIRST_401_BODY),
        MockResponse::unauthorized(SECOND_401_BODY),
    ])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone());

    let error = openai
        .generate_image(image_request())
        .await
        .expect_err("second 401 must return an error");

    anyhow::ensure!(
        error.contains(SECOND_401_BODY),
        "error lacks the second 401 body: {error}"
    );
    assert_eq!(server.requests().len(), 2);
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}

#[tokio::test]
async fn openai_generate_image_reports_error_when_retry_is_not_401() -> anyhow::Result<()> {
    let server = MockServer::start(vec![
        MockResponse::unauthorized(FIRST_401_BODY),
        MockResponse::server_error(SECOND_401_BODY),
    ])
    .await?;
    let provider = MockProvider::new("token-old", |_| Ok("token-new".to_string()));
    let openai = OpenAI::with_token_provider(provider.clone(), server.base_url.clone());

    let error = openai
        .generate_image(image_request())
        .await
        .expect_err("server error must return an error");

    anyhow::ensure!(
        error.starts_with("image request failed with HTTP 500") && error.contains(SECOND_401_BODY),
        "unexpected error: {error}"
    );
    assert_eq!(server.requests().len(), 2);
    assert_eq!(provider.renew_calls(), vec!["token-old".to_string()]);
    Ok(())
}
